use super::{autostart::{self, AutostartValue}, ActivityPhase, ModelState, Service};
use jchtools_foundation::background_runtime::{self, LoginStatus, Status, StatusBoard};
use jchtools_foundation::tool_catalog::CapabilityKey as Key;
pub(super) use jchtools_foundation::background_runtime::HostMode;

pub(super) fn init(mode: HostMode) {
    let board = background_runtime::init_host(mode);
    board.update_mode(mode);
    tracing::info!(event = "background_host_attached", ?mode, "工具箱后台已取得会话所有权");
}

fn read_autostart(
    board: Option<&StatusBoard>,
    read: impl FnOnce() -> Result<AutostartValue, String>,
) -> Result<AutostartValue, String> {
    let result = read();
    if let Some(board) = board {
        board.update_login(match &result {
            Ok(AutostartValue::Current) => LoginStatus::Enabled,
            Ok(AutostartValue::Absent) => LoginStatus::Disabled,
            Ok(AutostartValue::SystemDisabled) => LoginStatus::WindowsDisabled,
            Ok(AutostartValue::Other | AutostartValue::Corrupt) | Err(_) => LoginStatus::Unknown,
        });
    }
    result
}

pub(super) fn autostart_value() -> Result<AutostartValue, String> {
    read_autostart(background_runtime::host(), autostart::autostart_value)
}

pub(super) fn autostart_enabled() -> bool {
    matches!(autostart_value(), Ok(AutostartValue::Current))
}

pub(super) fn set_autostart(enabled: bool) -> Result<(), String> {
    write_autostart(
        background_runtime::host(), enabled, autostart::set_autostart, autostart::autostart_value,
    )
}

fn write_autostart(
    board: Option<&StatusBoard>,
    enabled: bool,
    write: impl FnOnce(bool) -> Result<(), String>,
    read: impl FnOnce() -> Result<AutostartValue, String>,
) -> Result<(), String> {
    let result = write(enabled);
    // 核读失败只影响状态，原写入操作仍保留它自己的明确回执。
    let _ = read_autostart(board, read);
    result
}

pub(super) fn publish_tray(registered: bool, retrying: bool) {
    if let Some(board) = background_runtime::host() {
        report_tray(board, registered, retrying);
    }
}

fn report_tray(board: &StatusBoard, registered: bool, retrying: bool) {
    let (status, reason) = match (registered, retrying) {
        (true, _) => (Status::Ready, None),
        (false, true) => (Status::Starting, Some("正在恢复通知区图标")),
        (false, false) => (Status::Failed, Some("通知区图标不可用")),
    };
    board.update(Key::Tray, status, reason);
}

pub(super) fn publish_tray_failure() {
    if let Some(board) = background_runtime::host() {
        report_tray_failure(board);
    }
}

fn report_tray_failure(board: &StatusBoard) {
    report_tray(board, false, false);
    for key in [Key::Screenshot, Key::ScreenshotCopy] {
        board.update(key, Status::Failed, Some("通知区热键未注册"));
    }
}

pub(super) fn publish_retirement(board: &StatusBoard) {
    board.update_mode(HostMode::Retiring);
    board.update(Key::SharedInference, Status::Stopping, None);
}

pub(super) fn publish_temporary_engine() {
    if let Some(board) = background_runtime::host() {
        report_temporary_engine(board, crate::xberg_runtime::hosted_engine_active());
    }
}

fn report_temporary_engine(board: &StatusBoard, active: Option<bool>) {
    let (status, reason) = match active {
        Some(true) => (Status::Working, None),
        Some(false) => (Status::Ready, None),
        None => (Status::Unknown, Some("无法确认共享引擎状态")),
    };
    board.update(Key::SharedInference, status, reason);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScreenshotActivity {
    Idle,
    Copy,
    Ocr,
    WaitingForModel,
}

fn screenshot_activity(phase: ActivityPhase, selecting_copy: bool, waiting_model: bool) -> ScreenshotActivity {
    match phase {
        ActivityPhase::Selecting if selecting_copy => ScreenshotActivity::Copy,
        ActivityPhase::Copying => ScreenshotActivity::Copy,
        ActivityPhase::Selecting | ActivityPhase::Processing if waiting_model => ScreenshotActivity::WaitingForModel,
        ActivityPhase::Selecting | ActivityPhase::Processing => ScreenshotActivity::Ocr,
        ActivityPhase::Idle => ScreenshotActivity::Idle,
    }
}

fn screenshot_status(
    activity: ScreenshotActivity,
    model: ModelState,
    ocr_hotkey: bool,
    copy_hotkey: bool,
    stopping: bool,
    inference_active: Option<bool>,
) -> [(Key, Status, Option<&'static str>); 3] {
    let idle = |available| match (stopping, available) {
        (true, _) => (Status::Stopping, None),
        (false, true) => (Status::Ready, None),
        (false, false) => (Status::Failed, Some("快捷键未注册，请在截图页检查组合")),
    };
    let (ocr, ocr_reason) = match activity {
        ScreenshotActivity::Ocr => (Status::Working, None),
        ScreenshotActivity::WaitingForModel => (Status::Starting, Some("截图正在等待模型")),
        _ if !ocr_hotkey || stopping => idle(ocr_hotkey),
        _ => match model {
            ModelState::Ready => idle(true),
            ModelState::Loading => (Status::Starting, None),
            ModelState::Uninitialized => (Status::Disabled, Some("未配置可用的截图模型")),
            ModelState::Error => (Status::Failed, Some("截图模型加载或连接失败")),
        },
    };
    let (copy, copy_reason) = if activity == ScreenshotActivity::Copy {
        (Status::Working, None)
    } else {
        idle(copy_hotkey)
    };
    let (inference, reason) = match (stopping, inference_active, model) {
        (true, _, _) => (Status::Stopping, None),
        (_, Some(true), ModelState::Error) => (Status::Working, Some("截图模型未就绪，其他推理正在运行")),
        (_, Some(true), _) => (Status::Working, None),
        (_, _, ModelState::Loading) => (Status::Starting, None),
        (_, _, ModelState::Uninitialized) => (Status::Disabled, Some("未配置可用的共享推理资产")),
        (_, _, ModelState::Error) => (Status::Failed, Some("共享模型加载或连接失败")),
        (_, Some(false), ModelState::Ready) => (Status::Ready, None),
        (_, None, ModelState::Ready) => (Status::Unknown, Some("无法确认共享引擎状态")),
    };
    [
        (Key::Screenshot, ocr, ocr_reason),
        (Key::ScreenshotCopy, copy, copy_reason),
        (Key::SharedInference, inference, reason),
    ]
}

impl Service {
    pub(super) fn publish_screenshot_status(&self) {
        if let Some(board) = background_runtime::host() {
            self.report_screenshot_status(board, crate::xberg_runtime::hosted_engine_active());
        }
    }

    fn report_screenshot_status(&self, board: &StatusBoard, inference_active: Option<bool>) {
        let (ocr_hotkey, copy_hotkey) = self.tray.registered_hotkeys();
        for (key, state, reason) in screenshot_status(
            screenshot_activity(self.phase, self.copy_task.is_some(), self.pending_image.is_some()),
            self.model,
            ocr_hotkey,
            copy_hotkey,
            self.exit_pending.is_some() || self.exit_for_update,
            inference_active,
        ) {
            board.update(key, state, reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_state_uses_verified_windows_result_and_does_not_hide_write_failure() {
        let board = StatusBoard::new("login-state".into(), HostMode::Manual);
        for (system, effective) in [
            (Ok(AutostartValue::Current), LoginStatus::Enabled),
            (Ok(AutostartValue::Absent), LoginStatus::Disabled),
            (Ok(AutostartValue::SystemDisabled), LoginStatus::WindowsDisabled),
            (Ok(AutostartValue::Other), LoginStatus::Unknown),
            (Ok(AutostartValue::Corrupt), LoginStatus::Unknown),
            (Err("系统状态不可读".into()), LoginStatus::Unknown),
        ] {
            assert_eq!(read_autostart(Some(&board), || system.clone()), system);
            assert_eq!(board.snapshot().login, effective);
        }

        let actual = std::cell::Cell::new(AutostartValue::SystemDisabled);
        let result = write_autostart(Some(&board), true,
            |requested| {
                assert!(requested);
                Err("Windows 拒绝启用".into())
            },
            || Ok(actual.get()),
        );
        assert_eq!(result, Err("Windows 拒绝启用".into()));
        assert_eq!(board.snapshot().login, LoginStatus::WindowsDisabled);
        let result = write_autostart(Some(&board), false,
            |requested| {
                assert!(!requested);
                actual.set(AutostartValue::Absent);
                Ok(())
            },
            || Ok(actual.get()),
        );
        assert_eq!(result, Ok(()));
        assert_eq!(board.snapshot().login, LoginStatus::Disabled);
        let result = write_autostart(Some(&board), true,
            |_| Ok(()),
            || Err("已写入，但核读暂不可用".into()),
        );
        assert_eq!(result, Ok(()));
        assert_eq!(board.snapshot().login, LoginStatus::Unknown);
    }

    #[test]
    fn temporary_engine_activity_and_tray_recovery_are_independent_in_one_snapshot() {
        let board = StatusBoard::new("notifications".into(), HostMode::Temporary);
        report_temporary_engine(&board, Some(true));
        assert_eq!(board.capability(Key::SharedInference), Some((false, Status::Working)));
        report_tray(&board, false, true);
        assert_eq!(board.capability(Key::Tray), Some((false, Status::Starting)));
        report_tray_failure(&board);
        assert_eq!(board.capability(Key::Tray), Some((false, Status::Failed)));
        assert_eq!(board.capability(Key::ScreenshotCopy), Some((false, Status::Failed)));
        assert_eq!(board.capability(Key::SharedInference), Some((false, Status::Working)));
        report_temporary_engine(&board, None);
        assert_eq!(board.capability(Key::SharedInference), Some((false, Status::Unknown)));
        report_tray(&board, true, false);
        assert_eq!(board.capability(Key::Tray), Some((false, Status::Ready)));
        report_temporary_engine(&board, Some(false));
        assert_eq!(board.capability(Key::SharedInference), Some((false, Status::Ready)));
    }

    #[test]
    fn resident_snapshot_tracks_shared_inference_without_imputing_hotkey_health() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, _, _) = super::super::service_fixture(dir.path());
        let board = StatusBoard::new("resident".into(), HostMode::Manual);
        service.phase = ActivityPhase::Processing;
        service.model = ModelState::Error;
        service.report_screenshot_status(&board, Some(true));
        let snapshot = board.snapshot();
        assert_eq!(board.capability(Key::Screenshot), Some((false, Status::Working)));
        assert_eq!(board.capability(Key::ScreenshotCopy), Some((false, Status::Failed)));
        assert!(snapshot.capabilities.iter().any(|item| {
            item.capability == Key::SharedInference && item.status == Status::Working
                && item.reason.as_deref().is_some_and(|text| text.contains("截图模型未就绪"))
        }));

        service.phase = ActivityPhase::Idle;
        service.model = ModelState::Ready;
        service.report_screenshot_status(&board, Some(false));
        assert_eq!(board.capability(Key::SharedInference), Some((false, Status::Ready)));
        service.report_screenshot_status(&board, None);
        assert_eq!(board.capability(Key::SharedInference), Some((false, Status::Unknown)));
        service.exit_for_update = true;
        service.report_screenshot_status(&board, Some(false));
        assert_eq!(board.capability(Key::ScreenshotCopy), Some((false, Status::Stopping)));
        assert_eq!(board.capability(Key::SharedInference), Some((false, Status::Stopping)));
        Ok(())
    }

    #[test]
    fn copying_and_hotkeys_are_independent_of_a_failed_model() {
        let selecting = screenshot_activity(ActivityPhase::Selecting, true, false);
        let [ocr, copy, inference] = screenshot_status(selecting, ModelState::Error, true, true, false, Some(false));
        assert_eq!(ocr.1, Status::Failed);
        assert_eq!(copy, (Key::ScreenshotCopy, Status::Working, None));
        assert_eq!(inference.1, Status::Failed);
        let waiting = screenshot_activity(ActivityPhase::Processing, false, true);
        let [ocr, copy, _] = screenshot_status(waiting, ModelState::Loading, true, true, false, Some(false));
        assert_eq!(ocr.1, Status::Starting);
        assert_eq!(copy.1, Status::Ready);
        let [ocr, copy, inference] = screenshot_status(ScreenshotActivity::Idle, ModelState::Loading, false, true, false, None);
        assert_eq!(ocr.1, Status::Failed);
        assert_eq!(copy.1, Status::Ready);
        assert_eq!(inference.1, Status::Starting);
        let [_, _, inference] = screenshot_status(ScreenshotActivity::Idle, ModelState::Ready, true, false, false, Some(true));
        assert_eq!(inference.1, Status::Working);
        let [_, _, inference] = screenshot_status(ScreenshotActivity::Idle, ModelState::Ready, true, true, true, Some(true));
        assert_eq!(inference.1, Status::Stopping);
        let [_, _, inference] = screenshot_status(ScreenshotActivity::Idle, ModelState::Uninitialized, false, true, false, Some(false));
        assert_eq!(inference.1, Status::Disabled);
    }
}
