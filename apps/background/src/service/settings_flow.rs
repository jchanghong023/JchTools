//! `Service` 的设置保存流程：热键替换回执（S8-01）、开机启动与设置文件落盘、回滚。

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::autostart::{autostart_update_required, AutostartValue};
use super::runtime::{autostart_value, set_autostart};
use super::settings::save_launcher;
use super::tray;
use super::{ActivityPhase, Command, ModelState, PendingCopyHotkey, PendingHotkey, Service, Work};

trait SettingsEffects {
    fn replace(
        &mut self,
        tray: &tray::TrayHandle,
        hotkey: String,
        copy: bool,
    ) -> tray::HotkeyReceipt;
    /// 托盘当前是否持有该用途的成功注册（对应 `registered_hotkeys`）。
    fn hotkey_registered(&self, tray: &tray::TrayHandle, copy: bool) -> bool;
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
    ) -> tray::HotkeyReceipt {
        if copy {
            tray.replace_copy(hotkey)
        } else {
            tray.replace(hotkey)
        }
    }

    fn hotkey_registered(&self, tray: &tray::TrayHandle, copy: bool) -> bool {
        let (ocr, copy_registered) = tray.registered_hotkeys();
        if copy {
            copy_registered
        } else {
            ocr
        }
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
    wait_after_timeout: bool,
    timeout: Duration,
    commands: &mpsc::Sender<Command>,
) {
    let result = match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = commands.send(kind.timed_out());
            if !wait_after_timeout {
                return;
            }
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
    pub(super) fn rollback_settings(
        &mut self,
        old_hotkey: &str,
        new_hotkey: &str,
        hotkey_changed: bool,
        reason: String,
    ) -> String {
        self.rollback_settings_with(
            old_hotkey,
            new_hotkey,
            hotkey_changed,
            reason,
            &mut SystemSettings,
        )
    }

    fn rollback_settings_with(
        &mut self,
        old_hotkey: &str,
        new_hotkey: &str,
        hotkey_changed: bool,
        reason: String,
        system: &mut impl SettingsEffects,
    ) -> String {
        let mut detail = reason;
        if hotkey_changed {
            match system.replace(&self.tray, old_hotkey.to_owned(), false) {
                tray::HotkeyReceipt::Done(Ok(())) => {
                    old_hotkey.clone_into(&mut self.settings.hotkey);
                }
                tray::HotkeyReceipt::Done(Err(_)) => {
                    new_hotkey.clone_into(&mut self.settings.hotkey);
                    let _ = write!(
                        detail,
                        "；原热键已无法恢复，当前仍使用 {new_hotkey}；请重新保存设置"
                    );
                }
                tray::HotkeyReceipt::Late(receiver) => {
                    // S8-01：恢复旧键的替换仍在托盘队列中，超时不是失败终态；
                    // 内存先按旧键记，迟到回执到达后再纠正（Restoring）。
                    old_hotkey.clone_into(&mut self.settings.hotkey);
                    self.pending_hotkey = Some(PendingHotkey::Restoring {
                        new_hotkey: new_hotkey.to_owned(),
                    });
                    self.spawn_receipt(receiver, true, ReceiptKind::Ocr);
                    detail.push_str("；原热键恢复仍在等待托盘确认");
                }
            }
        } else {
            old_hotkey.clone_into(&mut self.settings.hotkey);
        }
        self.settings.warning = Some(detail.clone());
        self.refresh_settings();
        detail
    }
    /// 首次等待超过 30 秒时通知界面；恢复旧键与同值确认必须继续持有
    /// 回执直到托盘明确返回，不能把等待耗尽裁成注册终态。
    fn spawn_receipt(
        &self,
        receiver: mpsc::Receiver<Result<(), String>>,
        wait_after_timeout: bool,
        kind: ReceiptKind,
    ) {
        let commands = self.commands.clone();
        let span = match kind {
            ReceiptKind::Ocr => tracing::Span::current(),
            ReceiptKind::Copy => tracing::Span::none(),
        };
        std::thread::spawn(move || {
            let _entered = span.enter();
            await_receipt(
                kind,
                &receiver,
                wait_after_timeout,
                Duration::from_secs(30),
                &commands,
            );
        });
    }
    pub(super) fn save_settings(&mut self, hotkey: &str, enabled: bool) -> Result<(), String> {
        self.save_settings_with(hotkey, enabled, &mut SystemSettings)
    }

    fn save_settings_with(
        &mut self,
        hotkey: &str,
        enabled: bool,
        system: &mut impl SettingsEffects,
    ) -> Result<(), String> {
        if self.phase != ActivityPhase::Idle || self.intake_paused() {
            return Err("请等待当前截图任务结束后保存设置".into());
        }
        if self.pending_hotkey.is_some() || self.pending_copy_hotkey.is_some() {
            return Err("上一次热键设置仍在等待托盘确认，请稍后再保存".into());
        }
        let keys = Some(tray::parse_hotkey(hotkey)?);
        if keys == tray::parse_hotkey(&self.settings.copy_hotkey).ok()
            && keys != tray::parse_hotkey(&self.settings.hotkey).ok()
        {
            return Err("OCR 与图片复制快捷键不能相同；原设置保持有效".into());
        }
        let old_hotkey = self.settings.hotkey.clone();
        let old_autostart = system.autostart()?;
        let hotkey_changed = old_hotkey != hotkey;
        if !hotkey_changed && !system.hotkey_registered(&self.tray, false) {
            // 已保存组合未变化且当前未注册（例如启动时被其他程序占用）：
            // 保存自启等无关设置不重试注册，也不把外部占用算作本次保存的
            // 冲突，照常落盘（O-14 / O-15）。
            tracing::info!(
                component = "snap_ocr_service",
                event = "ocr_hotkey_update_skipped",
                stage = "hotkey_replace",
                reason = "unchanged_unregistered",
                "已保存截图热键未变化且当前未注册，跳过替换"
            );
            return self.commit_settings_with(
                hotkey,
                &old_hotkey,
                false,
                old_autostart,
                enabled,
                system,
            );
        }
        // 热键真正变化时取得托盘的真实注册回执：同值且已生效由托盘幂等确认，
        // 确认前不写文件、不清除现有警告。
        match system.replace(&self.tray, hotkey.to_owned(), false) {
            tray::HotkeyReceipt::Done(Ok(())) => {
                hotkey.clone_into(&mut self.settings.hotkey);
            }
            tray::HotkeyReceipt::Done(Err(reason)) => {
                tracing::warn!(
                    component = "snap_ocr_service",
                    event = "ocr_hotkey_update_failed",
                    stage = "hotkey_replace",
                    error_type = "rejected",
                    "截图热键更新被拒绝"
                );
                return Err(reason);
            }
            tray::HotkeyReceipt::Late(receiver) => {
                self.pending_hotkey = Some(PendingHotkey::Saving {
                    hotkey: hotkey.to_owned(),
                    old_hotkey,
                    old_autostart,
                    autostart: enabled,
                });
                self.spawn_receipt(receiver, !hotkey_changed, ReceiptKind::Ocr);
                tracing::info!(
                    component = "snap_ocr_service",
                    event = "ocr_hotkey_update_pending",
                    result = "awaiting_receipt",
                    "截图热键注册等待托盘确认"
                );
                self.refresh_settings();
                return Ok(());
            }
        }
        self.commit_settings_with(
            hotkey,
            &old_hotkey,
            hotkey_changed,
            old_autostart,
            enabled,
            system,
        )
    }
    /// 保存收尾（热键已生效后）：开机启动与设置文件，任一失败走回滚。
    /// S8-01 起同步路径与迟到回执成功路径共用，保持主流程语义不变。
    pub(super) fn commit_settings(
        &mut self,
        hotkey: &str,
        old_hotkey: &str,
        hotkey_changed: bool,
        old_autostart: AutostartValue,
        enabled: bool,
    ) -> Result<(), String> {
        self.commit_settings_with(
            hotkey,
            old_hotkey,
            hotkey_changed,
            old_autostart,
            enabled,
            &mut SystemSettings,
        )
    }

    fn commit_settings_with(
        &mut self,
        hotkey: &str,
        old_hotkey: &str,
        hotkey_changed: bool,
        old_autostart: AutostartValue,
        enabled: bool,
        system: &mut impl SettingsEffects,
    ) -> Result<(), String> {
        let started = Instant::now();
        tracing::info!(
            component = "snap_ocr_service",
            event = "ocr_settings_save_started",
            "保存截图设置"
        );
        if let Err(reason) = self.settings.save(&self.root) {
            tracing::error!(
                component = "snap_ocr_service",
                event = "ocr_settings_save_failed",
                stage = "settings_file",
                error_type = "save_failed",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图设置文件保存失败"
            );
            return Err(self.rollback_settings_with(
                old_hotkey,
                hotkey,
                hotkey_changed,
                reason,
                system,
            ));
        }
        if autostart_update_required(old_autostart, enabled) {
            if let Err(mut reason) = system.set_autostart(enabled) {
                tracing::error!(
                    component = "snap_ocr_service",
                    event = "ocr_settings_save_failed",
                    stage = "autostart",
                    error_type = "update_failed",
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "截图开机启动设置更新失败"
                );
                // 注册表最后更新，设置文件写入失败不能清掉原有的系统禁用状态。
                if hotkey_changed {
                    old_hotkey.clone_into(&mut self.settings.hotkey);
                    if let Err(error) = self.settings.save(&self.root) {
                        let _ = write!(reason, "；无法恢复原快捷键设置：{error}");
                    }
                    hotkey.clone_into(&mut self.settings.hotkey);
                }
                return Err(self.rollback_settings_with(
                    old_hotkey,
                    hotkey,
                    hotkey_changed,
                    reason,
                    system,
                ));
            }
        }
        self.refresh_settings();
        tracing::info!(
            component = "snap_ocr_service",
            event = "ocr_settings_save_completed",
            elapsed_ms = crate::logging::elapsed_ms(started),
            result = "saved",
            "截图设置保存完成"
        );
        Ok(())
    }
    /// 迟到回执的裁决（S8-01）：按在途上下文 reconcile 到真实终态；
    /// `None` 表示等待线程的有界时限也耗尽（托盘长时间未泵消息）。
    pub(super) fn finish_hotkey_receipt(&mut self, outcome: Option<Result<(), String>>) {
        match self.pending_hotkey.take() {
            Some(PendingHotkey::Saving {
                hotkey,
                old_hotkey,
                old_autostart,
                autostart,
            }) => match outcome {
                Some(Ok(())) => {
                    hotkey.clone_into(&mut self.settings.hotkey);
                    // 待确认请求已接受，只有真实注册成功才能提交；同值重试不
                    // 属于新旧组合迁移，后续失败不需要再替换回相同组合。
                    if let Err(reason) = self.commit_settings(
                        &hotkey,
                        &old_hotkey,
                        hotkey != old_hotkey,
                        old_autostart,
                        autostart,
                    ) {
                        self.tray.notice(reason);
                    }
                }
                Some(Err(reason)) => {
                    // 托盘明确回执失败：Replace 失败路径不改托盘状态、旧键仍
                    // 生效；内存值与设置文件本就未动，无需回滚，直接上报。
                    tracing::warn!(
                        component = "snap_ocr_service",
                        event = "ocr_hotkey_update_failed",
                        stage = "hotkey_replace",
                        error_type = "receipt_failed",
                        "截图热键更新回执失败"
                    );
                    self.settings.warning = Some(reason.clone());
                    self.refresh_settings();
                    self.tray.notice(reason);
                }
                None => {
                    if hotkey == old_hotkey {
                        // 同值确认没有可回滚的新组合，继续持有原注册回执，
                        // 防止未确认时开放下一次保存或清除启动冲突警告。
                        self.pending_hotkey = Some(PendingHotkey::Saving {
                            hotkey,
                            old_hotkey,
                            old_autostart,
                            autostart,
                        });
                        self.settings.warning =
                            Some("快捷键仍在等待托盘注册确认，请稍后再保存".into());
                        self.refresh_settings();
                        return;
                    }
                    // 新键替换仍可能执行；把旧键排在其后恢复，并同样等待明确
                    // 回执。恢复也可能因旧键被占用而失败，不能无回执假称已恢复。
                    let detail = format!("快捷键确认超时，正在恢复 {old_hotkey}；请稍后重试保存");
                    let detail = self.rollback_settings(&old_hotkey, &hotkey, true, detail);
                    self.tray.notice(detail);
                }
            },
            Some(PendingHotkey::Restoring { new_hotkey, .. }) => {
                if outcome.is_none() {
                    self.pending_hotkey = Some(PendingHotkey::Restoring { new_hotkey });
                    self.settings.warning =
                        Some("原快捷键恢复仍在等待托盘确认，请稍后再保存".into());
                    self.refresh_settings();
                    return;
                }
                if matches!(outcome, Some(Ok(()))) {
                    tracing::info!(
                        component = "snap_ocr_service",
                        event = "ocr_hotkey_restore_completed",
                        result = "restored",
                        "原截图热键已恢复"
                    );
                    // 恢复成功：清除等待期提示（Late 分支写入的「仍在等待托盘
                    // 确认」不能残留误导），内存旧键即为终态。
                    self.settings.warning = Some("原快捷键已恢复".to_string());
                    self.refresh_settings();
                } else {
                    // 托盘明确拒绝恢复：实际仍持新键，内存值纠正为新键。
                    tracing::warn!(
                        component = "snap_ocr_service",
                        event = "ocr_hotkey_restore_failed",
                        stage = "hotkey_restore",
                        error_type = "confirmation_unavailable",
                        result = "new_hotkey_retained",
                        "原截图热键恢复未确认，保留当前热键"
                    );
                    new_hotkey.clone_into(&mut self.settings.hotkey);
                    let detail =
                        format!("原快捷键恢复未完成，当前仍使用 {new_hotkey}；请重新保存设置");
                    self.settings.warning = Some(detail.clone());
                    self.refresh_settings();
                    self.tray.notice(detail);
                }
            }
            None => {
                // 无在途上下文的孤立回执（理论不可达，防御）：失败时按当前
                // 内存键自愈重排，避免未知状态漂移。
                if let Some(Err(reason)) = outcome {
                    tracing::warn!(
                        kind = "hotkey_receipt_orphan",
                        "热键回执无对应上下文：{reason}"
                    );
                    let current = self.settings.hotkey.clone();
                    self.tray.replace_detached(current);
                }
            }
        }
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
        if self.phase != ActivityPhase::Idle || self.intake_paused() {
            return Err("请等待当前截图任务结束后保存设置".into());
        }
        if self.pending_hotkey.is_some() || self.pending_copy_hotkey.is_some() {
            return Err("上一次快捷键设置仍在等待托盘确认，请稍后再保存".into());
        }
        let keys = tray::parse_hotkey(hotkey)?;
        if Some(keys) == tray::parse_hotkey(&self.settings.hotkey).ok() {
            return Err("图片复制快捷键与 OCR 快捷键冲突；原设置保持有效".into());
        }
        if max_image_bytes == 0 {
            return Err("最大图片大小必须为正整数字节数".into());
        }
        self.copy_settings_error = None;
        let old_hotkey = self.settings.copy_hotkey.clone();
        if hotkey == old_hotkey && !system.hotkey_registered(&self.tray, true) {
            // 图片复制热键未变化且未注册：只保存图片上限，不重试注册，
            // 避免把外部占用误报为本次保存的冲突（O-14 / O-15）。
            tracing::info!(
                component = "snap_ocr_service",
                event = "copy_hotkey_update_skipped",
                stage = "hotkey_replace",
                reason = "unchanged_unregistered",
                "已保存图片复制热键未变化且当前未注册，跳过替换"
            );
            return self.commit_copy_settings(hotkey, &old_hotkey, max_image_bytes, system);
        }
        match system.replace(&self.tray, hotkey.to_owned(), true) {
            tray::HotkeyReceipt::Done(Ok(())) => {
                self.commit_copy_settings(hotkey, &old_hotkey, max_image_bytes, system)
            }
            tray::HotkeyReceipt::Done(Err(reason)) => {
                self.copy_settings_error = Some(reason.clone());
                Err(reason)
            }
            tray::HotkeyReceipt::Late(receiver) => {
                self.pending_copy_hotkey = Some(PendingCopyHotkey::Saving {
                    hotkey: hotkey.into(),
                    old_hotkey: old_hotkey.clone(),
                    max_image_bytes,
                });
                self.spawn_receipt(receiver, hotkey == old_hotkey, ReceiptKind::Copy);
                Ok(())
            }
        }
    }
    fn commit_copy_settings(
        &mut self,
        hotkey: &str,
        old_hotkey: &str,
        max_image_bytes: usize,
        system: &mut impl SettingsEffects,
    ) -> Result<(), String> {
        let old_limit = self.settings.max_image_bytes;
        hotkey.clone_into(&mut self.settings.copy_hotkey);
        self.settings.max_image_bytes = max_image_bytes;
        if let Err(reason) = self.settings.save(&self.root) {
            self.settings.max_image_bytes = old_limit;
            return Err(self.restore_copy_hotkey(old_hotkey, hotkey, reason, system));
        }
        self.copy_settings_error = None;
        self.refresh_settings();
        Ok(())
    }
    fn restore_copy_hotkey(
        &mut self,
        old_hotkey: &str,
        new_hotkey: &str,
        mut detail: String,
        system: &mut impl SettingsEffects,
    ) -> String {
        old_hotkey.clone_into(&mut self.settings.copy_hotkey);
        let mut awaiting_restore = false;
        if old_hotkey != new_hotkey {
            match system.replace(&self.tray, old_hotkey.into(), true) {
                tray::HotkeyReceipt::Done(Ok(())) => {}
                tray::HotkeyReceipt::Done(Err(_)) => {
                    new_hotkey.clone_into(&mut self.settings.copy_hotkey);
                    let _ = write!(
                        detail,
                        "；原图片复制热键无法恢复，当前仍使用 {new_hotkey}；请重新保存"
                    );
                }
                tray::HotkeyReceipt::Late(receiver) => {
                    self.pending_copy_hotkey = Some(PendingCopyHotkey::Restoring {
                        new_hotkey: new_hotkey.into(),
                    });
                    self.spawn_receipt(receiver, true, ReceiptKind::Copy);
                    awaiting_restore = true;
                }
            }
        }
        // 恢复等待只属于当前状态；确认恢复后，保存失败仍是终态。
        self.copy_settings_error = Some(detail.clone());
        if awaiting_restore {
            detail.push_str("；原图片复制热键恢复仍在等待托盘确认");
        }
        self.settings.warning = Some(detail.clone());
        detail
    }
    pub(super) fn finish_copy_hotkey_receipt(&mut self, outcome: Option<Result<(), String>>) {
        self.finish_copy_hotkey_receipt_with(outcome, &mut SystemSettings);
    }

    fn finish_copy_hotkey_receipt_with(
        &mut self,
        outcome: Option<Result<(), String>>,
        system: &mut impl SettingsEffects,
    ) {
        match self.pending_copy_hotkey.take() {
            Some(PendingCopyHotkey::Saving {
                hotkey,
                old_hotkey,
                max_image_bytes,
            }) => match outcome {
                Some(Ok(())) => {
                    if let Err(reason) =
                        self.commit_copy_settings(&hotkey, &old_hotkey, max_image_bytes, system)
                    {
                        self.tray.notice(reason);
                    }
                }
                Some(Err(reason)) => {
                    self.copy_settings_error = Some(reason.clone());
                    self.settings.warning = Some(reason.clone());
                    self.tray.notice(reason);
                }
                None if hotkey == old_hotkey => {
                    self.pending_copy_hotkey = Some(PendingCopyHotkey::Saving {
                        hotkey,
                        old_hotkey,
                        max_image_bytes,
                    });
                    self.settings.warning =
                        Some("图片复制快捷键仍在等待托盘确认，请稍后再保存".into());
                }
                None => {
                    let detail = self.restore_copy_hotkey(
                        &old_hotkey,
                        &hotkey,
                        "图片复制快捷键确认超时，本次设置未保存；请重新保存".into(),
                        system,
                    );
                    self.tray.notice(detail);
                }
            },
            Some(PendingCopyHotkey::Restoring { new_hotkey }) => match outcome {
                None => {
                    self.pending_copy_hotkey = Some(PendingCopyHotkey::Restoring { new_hotkey });
                    self.settings.warning = Some("原图片复制快捷键恢复仍在等待托盘确认".into());
                }
                Some(Ok(())) => self.settings.warning = Some("原图片复制快捷键已恢复".into()),
                Some(Err(_)) => {
                    self.settings.copy_hotkey = new_hotkey;
                    let detail = format!(
                        "原图片复制快捷键未能恢复，当前仍使用 {}；请重新保存",
                        self.settings.copy_hotkey
                    );
                    self.settings.warning = Some(detail.clone());
                    self.copy_settings_error = Some(detail.clone());
                    self.tray.notice(detail);
                }
            },
            None => {}
        }
        self.refresh_settings();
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
        ocr_registered: bool,
        copy_registered: bool,
        autostart: Result<AutostartValue, String>,
        set_result: Result<(), String>,
        writes: Vec<bool>,
        block_settings_restore: Option<PathBuf>,
    }

    impl Desktop {
        fn new(receipts: impl IntoIterator<Item = tray::HotkeyReceipt>) -> Self {
            Self {
                receipts: receipts.into_iter().collect(),
                active: "Ctrl+Alt+O".into(),
                copy_active: "Ctrl+Alt+C".into(),
                ocr_registered: true,
                copy_registered: true,
                autostart: Ok(AutostartValue::Absent),
                set_result: Ok(()),
                writes: Vec::new(),
                block_settings_restore: None,
            }
        }
    }

    impl SettingsEffects for Desktop {
        fn replace(
            &mut self,
            _: &tray::TrayHandle,
            hotkey: String,
            copy: bool,
        ) -> tray::HotkeyReceipt {
            let receipt = self.receipts.pop_front().unwrap();
            if matches!(receipt, tray::HotkeyReceipt::Done(Ok(()))) {
                if copy {
                    self.copy_active = hotkey;
                    self.copy_registered = true;
                } else {
                    self.active = hotkey;
                    self.ocr_registered = true;
                }
            }
            receipt
        }

        fn hotkey_registered(&self, _: &tray::TrayHandle, copy: bool) -> bool {
            if copy {
                self.copy_registered
            } else {
                self.ocr_registered
            }
        }

        fn autostart(&mut self) -> Result<AutostartValue, String> {
            self.autostart.clone()
        }

        fn set_autostart(&mut self, enabled: bool) -> Result<(), String> {
            self.writes.push(enabled);
            if let Some(path) = self.block_settings_restore.take() {
                fs::create_dir(path).unwrap();
            }
            self.set_result.clone()
        }
    }

    #[test]
    fn settings_are_not_committed_until_registered_and_autostart_failure_rolls_back(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let new_hotkey = "Ctrl+Shift+F9";
        let mut desktop = Desktop::new([]);
        desktop.autostart = Err("无法读取当前用户开机启动项".into());
        assert_eq!(
            service.save_settings_with(new_hotkey, true, &mut desktop),
            Err("无法读取当前用户开机启动项".into())
        );
        assert_eq!(service.settings.hotkey, desktop.active);
        assert_eq!(Settings::load(dir.path()).hotkey, "Ctrl+Alt+O");

        let mut desktop = Desktop::new([tray::HotkeyReceipt::Done(Err("热键占用".into()))]);
        assert_eq!(
            service.save_settings_with(new_hotkey, true, &mut desktop),
            Err("热键占用".into())
        );
        assert!(desktop.writes.is_empty());
        assert_eq!(Settings::load(dir.path()).hotkey, "Ctrl+Alt+O");

        let mut desktop = Desktop::new([
            tray::HotkeyReceipt::Done(Ok(())),
            tray::HotkeyReceipt::Done(Ok(())),
        ]);
        desktop.set_result = Err("系统禁止自动启动".into());
        assert_eq!(
            service.save_settings_with(new_hotkey, true, &mut desktop),
            Err("系统禁止自动启动".into())
        );
        assert_eq!(desktop.writes, [true]);
        assert_eq!(service.settings.hotkey, desktop.active);
        assert_eq!(Settings::load(dir.path()).hotkey, "Ctrl+Alt+O");

        let mut desktop = Desktop::new([tray::HotkeyReceipt::Done(Ok(()))]);
        service
            .save_settings_with(new_hotkey, true, &mut desktop)
            .unwrap();
        assert_eq!(desktop.writes, [true]);
        assert_eq!(Settings::load(dir.path()).hotkey, new_hotkey);
        Ok(())
    }

    #[test]
    fn unavailable_settings_file_does_not_change_autostart() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        fs::create_dir(dir.path().join("settings.json.new"))?;
        let mut desktop = Desktop::new([
            tray::HotkeyReceipt::Done(Ok(())),
            tray::HotkeyReceipt::Done(Ok(())),
        ]);
        assert!(service
            .save_settings_with("Ctrl+Shift+F9", true, &mut desktop)
            .is_err());
        assert!(desktop.writes.is_empty());
        assert_eq!(desktop.active, "Ctrl+Alt+O");
        assert_eq!(Settings::load(dir.path()).hotkey, "Ctrl+Alt+O");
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
            .save_settings_with("Ctrl+Shift+F9", true, &mut desktop)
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
        desktop.ocr_registered = false;

        service
            .save_settings_with(&saved_hotkey, true, &mut desktop)
            .unwrap();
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
        send.send(Ok(())).unwrap();
        service.handle(commands.recv_timeout(Duration::from_secs(2)).unwrap());
        let loaded = Settings::load(dir.path());
        assert_eq!(loaded.copy_hotkey, "Ctrl+Shift+F9");
        assert_eq!(loaded.max_image_bytes, 321_000);
        assert_eq!(loaded.hotkey, "Ctrl+Alt+O");
        Ok(())
    }

    #[test]
    fn failed_copy_save_keeps_original_size_even_when_old_shortcut_cannot_be_restored(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        fs::create_dir(dir.path().join("settings.json.new"))?;
        let mut desktop = Desktop::new([
            tray::HotkeyReceipt::Done(Ok(())),
            tray::HotkeyReceipt::Done(Err("占用".into())),
        ]);
        let error = service
            .save_copy_settings_with("Ctrl+Shift+F9", 321_000, &mut desktop)
            .unwrap_err();
        assert!(error.contains("原图片复制热键无法恢复"));
        assert_eq!(service.settings.copy_hotkey, desktop.copy_active);
        let stored = Settings::load(dir.path());
        assert_eq!(stored.copy_hotkey, "Ctrl+Alt+C");
        assert_eq!(stored.max_image_bytes, service.settings.max_image_bytes);
        assert_ne!(stored.max_image_bytes, 321_000);
        Ok(())
    }

    #[test]
    fn copy_timeout_restoration_clears_the_waiting_message_but_keeps_the_original_failure(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, commands) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let limit = service.settings.max_image_bytes;
        let old_hotkey = service.settings.copy_hotkey.clone();
        service.pending_copy_hotkey = Some(PendingCopyHotkey::Saving {
            hotkey: "Ctrl+Shift+F9".into(),
            old_hotkey: old_hotkey.clone(),
            max_image_bytes: limit + 1,
        });
        let (reply, receive) = mpsc::channel();
        let mut desktop = Desktop::new([tray::HotkeyReceipt::Late(receive)]);

        service.finish_copy_hotkey_receipt_with(None, &mut desktop);
        assert!(matches!(
            service.pending_copy_hotkey,
            Some(PendingCopyHotkey::Restoring { .. })
        ));
        assert!(service
            .settings
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("等待托盘确认")));
        assert!(service
            .save_copy_settings_with("Ctrl+Shift+F10", limit, &mut desktop)
            .unwrap_err()
            .contains("等待托盘"));

        reply.send(Ok(())).unwrap();
        service.handle(commands.recv_timeout(Duration::from_secs(2)).unwrap());
        let status = service.status_with_autostart(&Ok(AutostartValue::Absent));
        assert_eq!(status["settings_pending"], false);
        let error = status["copy_settings_error"].as_str().unwrap();
        assert!(error.contains("确认超时"));
        assert!(!error.contains("等待托盘确认"), "{error}");
        assert!(!error.contains("正在恢复"), "{error}");
        assert!(status["error"].as_str().unwrap().contains("已恢复"));
        let stored = Settings::load(dir.path());
        assert_eq!(stored.copy_hotkey, old_hotkey);
        assert_eq!(stored.max_image_bytes, limit);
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
        let mut desktop = Desktop::new([
            tray::HotkeyReceipt::Done(Ok(())),
            tray::HotkeyReceipt::Done(Ok(())),
        ]);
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
    fn ocr_late_commit_reports_retained_key_when_settings_write_and_rollback_are_unavailable(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        fs::create_dir(dir.path().join("settings.json.new"))?;
        let old_hotkey = service.settings.hotkey.clone();
        let new_hotkey = "Ctrl+Shift+F9";
        service.pending_hotkey = Some(PendingHotkey::Saving {
            hotkey: new_hotkey.into(),
            old_hotkey: old_hotkey.clone(),
            old_autostart: AutostartValue::Absent,
            autostart: false,
        });

        service.handle(Command::HotkeyReplaced(Ok(())));
        assert!(service.pending_hotkey.is_none());
        assert_eq!(service.settings.hotkey, new_hotkey);
        assert_eq!(Settings::load(dir.path()).hotkey, old_hotkey);
        let warning = service.settings.warning.as_deref().unwrap();
        assert!(warning.contains("原热键已无法恢复"));
        assert!(warning.contains(new_hotkey));
        Ok(())
    }

    #[test]
    fn autostart_failure_reports_failed_disk_rollback_even_after_restoring_the_active_key(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = service_fixture(dir.path());
        service.settings.save(dir.path()).unwrap();
        let old_hotkey = service.settings.hotkey.clone();
        let new_hotkey = "Ctrl+Shift+F9";
        let mut desktop = Desktop::new([
            tray::HotkeyReceipt::Done(Ok(())),
            tray::HotkeyReceipt::Done(Ok(())),
        ]);
        desktop.set_result = Err("系统禁止自动启动".into());
        desktop.block_settings_restore = Some(dir.path().join("settings.json.new"));

        let (result, events) = super::super::record_test_logs(|| {
            service.save_settings_with(new_hotkey, true, &mut desktop)
        });
        let error = result.unwrap_err();
        assert!(events.iter().any(|event| {
            event
                .get("event")
                .is_some_and(|name| name == "ocr_settings_save_failed")
                && event.get("stage").is_some_and(|stage| stage == "autostart")
        }));
        assert!(error.contains("系统禁止自动启动"));
        assert!(error.contains("无法恢复原快捷键设置"));
        assert_eq!(desktop.active, old_hotkey);
        assert_eq!(service.settings.hotkey, old_hotkey);
        assert_eq!(service.settings.warning.as_deref(), Some(error.as_str()));
        assert_eq!(Settings::load(dir.path()).hotkey, new_hotkey);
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
            .save_settings_with("Ctrl+Shift+F9", true, &mut desktop)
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
    fn timed_out_registration_does_not_publish_late_result_unless_confirmation_is_required() {
        for kind in [ReceiptKind::Ocr, ReceiptKind::Copy] {
            for still_waiting in [false, true] {
                let (reply, receive) = mpsc::channel();
                let (commands, events) = mpsc::channel();
                std::thread::scope(|scope| {
                    scope.spawn(move || {
                        await_receipt(kind, &receive, still_waiting, Duration::ZERO, &commands)
                    });
                    let timeout = events.recv_timeout(Duration::from_secs(2)).unwrap();
                    assert!(matches!(
                        (kind, timeout),
                        (ReceiptKind::Ocr, Command::HotkeyReceiptTimedOut)
                            | (ReceiptKind::Copy, Command::CopyHotkeyReceiptTimedOut)
                    ));
                    drop(reply);
                    let terminal = events.recv_timeout(Duration::from_secs(2));
                    if still_waiting {
                        assert!(
                            matches!(terminal, Ok(Command::HotkeyReplaced(Err(reason)) | Command::CopyHotkeyReplaced(Err(reason))) if reason.contains("通道已关闭"))
                        );
                    } else {
                        assert!(matches!(
                            terminal,
                            Err(mpsc::RecvTimeoutError::Disconnected)
                        ));
                    }
                });
            }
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
