use super::{gui_activity_in_flight, AppWindow, ComponentHandle, Rc, RefCell, State};
use jchtools_assets::app_update::{self, Status};
use jchtools_ui::{ClipBridge, CodeAgentSharing, Meeting, UpdateView};
use std::{
    rc::Weak,
    sync::{mpsc, Arc},
    time::Duration,
};

fn present(ui: &AppWindow, status: Status) {
    let mut view = UpdateView {
        progress: -1.0,
        ..UpdateView::default()
    };
    view.message = match status {
        Status::Idle => "检查是否有可下载的正式版。".into(),
        Status::Checking => {
            view.working = true;
            "正在检查正式版更新…".into()
        }
        Status::Downloading(received, total) => {
            view.working = true;
            let percent = (u128::from(received.min(total)) * 100)
                .checked_div(u128::from(total))
                .and_then(|value| u8::try_from(value).ok())
                .unwrap_or_default();
            view.progress = f32::from(percent) / 100.0;
            format!("正在下载正式版 · {percent}%").into()
        }
        Status::Ready(version) => {
            let message = format!("版本 {version} 已下载并验证。打开安装器后，工具箱将正常关闭。");
            view.version = version.into();
            message.into()
        }
        Status::Failed(error) => {
            view.failed = true;
            format!("更新未完成：{error}").into()
        }
        Status::Current => "当前已是最新正式版。".into(),
        Status::Installing => {
            view.working = true;
            "安装器正在使用此更新。".into()
        }
    };
    // 手动检查和轮询都会更新页面。两次轮询之间可能已显示过「检查中」，
    // 因此只能对照页面当前内容去重，不能跳过和上次轮询相同的结果。
    if ui.get_update_view() != view {
        ui.set_update_view(view);
    }
}

fn poll_updates(
    mut read: impl FnMut() -> Status,
    mut publish: impl FnMut(Status) -> bool,
    mut wait: impl FnMut(Duration) -> bool,
) {
    loop {
        let status = read();
        let interval = if matches!(status, Status::Checking | Status::Downloading(..)) {
            Duration::from_millis(400)
        } else {
            Duration::from_secs(2)
        };
        if !publish(status) || !wait(interval) {
            break;
        }
    }
}

fn watch(ui: &AppWindow, life: &Arc<()>) -> std::io::Result<mpsc::Sender<()>> {
    let weak = ui.as_weak();
    let life = Arc::downgrade(life);
    let (stop, stopped) = mpsc::channel();
    drop(
        std::thread::Builder::new()
            .name("app-update-status".into())
            .spawn(move || {
                poll_updates(
                    app_update::status,
                    |status| {
                        let life = life.clone();
                        weak.upgrade_in_event_loop(move |ui| {
                            if life.strong_count() != 0 && ui.get_screen() == 1 {
                                present(&ui, status);
                            }
                        })
                        .is_ok()
                    },
                    |interval| {
                        stopped.recv_timeout(interval) == Err(mpsc::RecvTimeoutError::Timeout)
                    },
                );
            })?,
    );
    Ok(stop)
}

fn manual_check() -> Result<Status, String> {
    #[cfg(windows)]
    if super::snap_ocr::snap_update_request("check-updates")?.is_some() {
        return Ok(app_update::status());
    }
    Ok(app_update::check())
}

fn start_installer(version: &str) -> Result<(), String> {
    app_update::install(version, || {
        #[cfg(windows)]
        if super::snap_ocr::snap_update_request("can-shutdown-for-update")?.is_none() {
            jchtools_xberg::xberg_runtime::background_control_for_update(false)?;
        }
        Ok(())
    })?;
    #[cfg(windows)]
    stop_background()
        .map_err(|error| format!("安装器已打开，但无法安全退出：{error}。请关闭安装器后重试。"))?;
    Ok(())
}

#[cfg(windows)]
fn stop_background() -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};
    let Some(process) = super::snap_ocr::snap_update_request("shutdown-for-update")? else {
        return jchtools_xberg::xberg_runtime::background_control_for_update(true);
    };
    // SAFETY: 持有已核实的进程句柄；只等待它正常退出，不终止进程。
    if unsafe { WaitForSingleObject(process.as_raw_handle().cast(), 5_000) } != WAIT_OBJECT_0 {
        return Err("截图后台未在等待时间内退出".into());
    }
    Ok(())
}

fn can_close(ui: &AppWindow, state: &RefCell<State>, clipboard_sending: bool) -> bool {
    let meeting = ui.global::<Meeting<'_>>();
    let clipboard = ui.global::<ClipBridge<'_>>();
    !gui_activity_in_flight(ui)
        && !ui.global::<CodeAgentSharing<'_>>().get_trial_active()
        && !meeting.get_pending()
        && !meeting.get_saving()
        && !clipboard_sending
        && !clipboard.get_preparing()
        && clipboard.get_can_test()
        && ui.get_confirm_kind() == 0
        && !state.borrow().close_after
}

fn begin_install(ui: &AppWindow, state: &RefCell<State>, clipboard_sending: bool) -> bool {
    if super::exit_paused() || ui.get_update_handoff() || ui.get_update_check_pending() {
        return false;
    }
    if !can_close(ui, state, clipboard_sending) {
        ui.set_update_error("任务或确认操作仍在进行。请完成后再次点击「立即安装」。".into());
        return false;
    }
    ui.set_update_error("".into());
    ui.set_update_handoff(true);
    true
}

fn install_error(ui: &AppWindow, error: String) {
    ui.set_update_handoff(false);
    ui.set_update_error(error.into());
}

fn finish_install(
    ui: &AppWindow,
    state: &RefCell<State>,
    clipboard_sending: bool,
    quit: impl FnOnce() -> Result<(), String>,
) {
    // 不使用会弹出「取消任务后退出」的确认路径；安装意图不是取消任务的授权。
    if !can_close(ui, state, clipboard_sending) {
        install_error(
            ui,
            "安装器已打开，但仍有任务或确认操作，工具箱未关闭。请关闭安装器后重试。".into(),
        );
    } else if let Err(error) = quit() {
        install_error(
            ui,
            format!("安装器已打开，但工具箱无法关闭：{error}。请关闭安装器后重试。"),
        );
    }
}

pub(super) fn wire(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    clipboard: Weak<super::cross_clipboard::Controller>,
) {
    {
        let weak = ui.as_weak();
        let watch_life = RefCell::new(None);
        ui.on_update_visible_changed(move |visible| {
            let Some(ui) = weak.upgrade() else { return };
            let mut watch_life = watch_life.borrow_mut();
            if !visible {
                *watch_life = None;
                return;
            }
            if watch_life.is_none() {
                let life = Arc::new(());
                match watch(&ui, &life) {
                    Ok(stop) => *watch_life = Some((life, stop)),
                    Err(error) => {
                        present(&ui, Status::Failed(format!("无法读取更新状态：{error}")))
                    }
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_update_check(move || {
            let Some(ui) = weak.upgrade() else { return };
            if super::exit_paused()
                || ui.get_screen() != 1
                || ui.get_confirm_kind() != 0
                || ui.get_update_view().working
                || ui.get_update_check_pending()
                || ui.get_update_handoff()
            {
                return;
            }
            ui.set_update_error("".into());
            ui.set_update_check_pending(true);
            let weak = ui.as_weak();
            if let Err(error) = std::thread::Builder::new()
                .name("app-update-check".into())
                .spawn(move || {
                    let result = manual_check();
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        ui.set_update_check_pending(false);
                        match result {
                            Ok(status) => present(&ui, status),
                            Err(error) => {
                                ui.set_update_error(format!("无法检查更新：{error}").into());
                            }
                        }
                    });
                })
            {
                ui.set_update_check_pending(false);
                ui.set_update_error(format!("无法开始检查：{error}").into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let clipboard = clipboard.clone();
        ui.on_update_install(move |version| {
            let Some(ui) = weak.upgrade() else { return };
            let sending = clipboard
                .upgrade()
                .is_some_and(|clipboard| clipboard.sending());
            if ui.get_screen() != 1 || version.is_empty() || !begin_install(&ui, &state, sending) {
                return;
            }
            let version = version.to_string();
            let weak = ui.as_weak();
            if let Err(error) = std::thread::Builder::new()
                .name("app-update-install".into())
                .spawn(move || {
                    let result = start_installer(&version);
                    let _ = weak.upgrade_in_event_loop(move |ui| match result {
                        Ok(()) => ui.invoke_update_installer_started(),
                        Err(error) => install_error(&ui, error),
                    });
                })
            {
                install_error(&ui, format!("无法准备安装：{error}"));
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_update_installer_started(move || {
            if let Some(ui) = weak.upgrade() {
                if super::exit_stopping() {
                    // 整应用协调负责退出；安装回调不能跳过仍在收尾的窗口任务。
                    ui.set_update_handoff(false);
                    return;
                }
                let sending = clipboard
                    .upgrade()
                    .is_some_and(|clipboard| clipboard.sending());
                finish_install(&ui, &state, sending, || {
                    super::wiring::quit_window(&state).map_err(|error| error.to_string())
                });
            }
        });
    }
    ui.set_update_enabled(true);
    if let Some(version) = app_update::activation().filter(|v| !v.is_empty()) {
        ui.invoke_update_install(version.into());
    }
    ui.invoke_update_visible_changed(ui.get_screen() == 1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::gui_tests::with_gui;

    // P-16：手动请求在两次轮询之间短暂显示忙碌，后台最终结果与之前相同。
    fn poll_across_manual_check(ui: &AppWindow, result: Status, busy: Status) {
        let mut polls = 0;
        poll_updates(
            || result.clone(),
            |status| {
                present(ui, status);
                true
            },
            |_| {
                polls += 1;
                if polls == 1 {
                    assert!(!ui.get_update_view().working);
                    if result == Status::Current {
                        assert_eq!(ui.get_update_view().message, "当前已是最新正式版。");
                    }
                    present(ui, busy.clone());
                    assert!(ui.get_update_view().working);
                }
                polls < 2
            },
        );
    }

    #[test]
    fn fast_manual_check_restores_unchanged_result() {
        with_gui(|app| {
            let ui = &app.ui;
            ui.invoke_navigation(1);
            poll_across_manual_check(ui, Status::Current, Status::Checking);
            assert!(
                !ui.get_update_view().working,
                "检查已完成，检查按钮仍被禁用"
            );
            assert_eq!(ui.get_update_view().message, "当前已是最新正式版。");
        })
        .unwrap();
    }

    #[test]
    fn repeated_update_result_restores_retry_or_install_after_progress() {
        // P-16：重试仍失败、重新校验同一安装包时也要退出忙碌状态。
        with_gui(|app| {
            let ui = &app.ui;
            ui.invoke_navigation(1);
            for result in [
                Status::Failed("网络连接中断".into()),
                Status::Ready("1.10.12".into()),
            ] {
                poll_across_manual_check(ui, result.clone(), Status::Downloading(1, 2));
                let view = ui.get_update_view();
                assert!(!view.working && view.progress < 0.0);
                if let Status::Failed(error) = result {
                    assert!(view.failed && view.message.contains(&error));
                    assert!(view.version.is_empty());
                } else {
                    assert!(!view.failed);
                    assert_eq!(view.version, "1.10.12");
                }
            }
        })
        .unwrap();
    }

    #[test]
    fn about_update_keeps_progress_across_navigation_and_restores_install_action() {
        with_gui(|app| {
            let ui = &app.ui;
            ui.invoke_navigation(1);
            present(ui, Status::Downloading(3_221_225_472, 4_294_967_296));
            assert!((ui.get_update_view().progress - 0.75).abs() < f32::EPSILON);
            assert!(ui.get_update_view().version.is_empty());
            ui.invoke_navigation(7);
            present(ui, Status::Ready("1.10.12".into()));
            ui.invoke_navigation(1);
            assert_eq!(ui.get_update_view().version, "1.10.12");
            assert!(!ui.get_update_view().working);
            assert!(ui.get_update_view().progress < 0.0);
            present(ui, Status::Failed("网络连接中断".into()));
            assert!(ui.get_update_view().failed);
            assert!(
                ui.get_update_view().version.is_empty(),
                "失败不能误显示旧安装按钮"
            );
            assert!(ui.get_update_view().message.contains("网络连接中断"));
        })
        .unwrap();
    }

    #[test]
    fn update_handoff_refuses_busy_or_duplicate_and_never_retries_automatically() {
        with_gui(|app| {
            let ui = &app.ui;
            ui.invoke_navigation(1);
            present(ui, Status::Ready("1.10.12".into()));
            ui.set_convert_preparing(true);
            assert!(!begin_install(ui, &app.state, false));
            assert!(ui.get_update_error().contains("仍在进行"));
            ui.set_convert_preparing(false);
            assert!(!ui.get_update_handoff());
            assert!(begin_install(ui, &app.state, false));
            assert!(!begin_install(ui, &app.state, false));
            ui.invoke_select_tool("markdown-converter".into());
            assert_eq!(ui.get_screen(), 1);
            install_error(ui, "启动安装器失败".into());
            assert_eq!(ui.get_update_error(), "启动安装器失败");
            assert!(!ui.get_update_handoff());
            assert_eq!(ui.get_update_view().version, "1.10.12");
            assert!(begin_install(ui, &app.state, false));
            ui.set_busy(true);
            finish_install(ui, &app.state, false, || {
                panic!("不能为了安装取消任务或关窗")
            });
            assert!(ui.get_update_error().contains("工具箱未关闭"));
            assert_eq!(ui.get_confirm_kind(), 0);
            ui.set_busy(false);
            assert!(begin_install(ui, &app.state, false));
            finish_install(ui, &app.state, false, || Err("事件循环拒绝退出".into()));
            assert!(ui.get_update_error().contains("事件循环拒绝退出"));
            assert!(!ui.get_update_handoff());

            assert!(begin_install(ui, &app.state, false));
            let mut closed = false;
            finish_install(ui, &app.state, false, || {
                closed = true;
                Ok(())
            });
            assert!(closed, "后台安全交接完成后必须请求正常关窗");
        })
        .unwrap();
    }
}
