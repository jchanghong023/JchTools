//! 主线程视图、定时器与后台系统接口；控制器不直接依赖窗口或系统剪贴板。
use jchtools_ui::PageKey;
use super::draft::DraftView;
use super::{
    transport, AppWindow, Arc, AtomicBool, ClipBridge, ClipLogRow, ComponentHandle, Duration,
    Input, Item, Mutex, SharedString, Timer, TimerMode,
};
use chrono::{DateTime, FixedOffset};
use futures_channel::oneshot;
use slint::{ModelRc, VecModel};
use std::time::Instant;

pub(in crate::gui) trait ClipboardView: DraftView {
    fn get_repository(&self) -> SharedString;
    fn set_repository(&self, value: SharedString);
    fn get_address(&self) -> SharedString;
    fn set_address(&self, value: SharedString);
    fn set_test_feedback(&self, value: SharedString);
    fn focus_draft(&self);
    fn set_preparing(&self, value: bool);
    fn get_can_send(&self) -> bool;
    fn set_can_send(&self, value: bool);
    fn get_error(&self) -> SharedString;
    fn set_error(&self, value: SharedString);
    fn set_status(&self, value: SharedString);
    fn get_can_configure(&self) -> bool;
    fn set_can_configure(&self, value: bool);
    fn get_can_test(&self) -> bool;
    fn set_can_test(&self, value: bool);
    fn set_paused(&self, value: bool);
    fn set_byte_count(&self, value: i32);
    fn set_too_large(&self, value: bool);
    fn set_logs(&self, rows: Vec<ClipLogRow>);
    fn selection(&self) -> (i32, i32);
    fn insert_text(&self, text: SharedString);
}

macro_rules! forward_properties {
    (get $($getter:ident: $ret:ty),*; set $($setter:ident: $arg:ty),* $(;)?) => {
        $(fn $getter(&self) -> $ret { self.$getter() })*
        $(fn $setter(&self, value: $arg) { self.$setter(value); })*
    };
}

impl ClipboardView for ClipBridge<'_> {
    forward_properties! {
        get get_repository: SharedString, get_address: SharedString, get_can_send: bool,
            get_can_configure: bool, get_can_test: bool, get_error: SharedString;
        set set_repository: SharedString, set_address: SharedString, set_test_feedback: SharedString,
            set_preparing: bool, set_can_send: bool, set_can_configure: bool, set_error: SharedString,
            set_status: SharedString, set_can_test: bool, set_paused: bool, set_byte_count: i32, set_too_large: bool;
    }
    fn focus_draft(&self) {
        self.set_focus_request(self.get_focus_request().wrapping_add(1));
    }
    fn set_logs(&self, rows: Vec<ClipLogRow>) {
        self.set_logs(ModelRc::new(VecModel::from(rows)));
    }
    fn selection(&self) -> (i32, i32) {
        (self.get_selection_start(), self.get_selection_end())
    }
    fn insert_text(&self, text: SharedString) {
        self.invoke_insert_text(text);
    }
}

pub(in crate::gui) trait Window {
    type View<'a>: ClipboardView
    where
        Self: 'a;
    fn clip(&self) -> Self::View<'_>;
    fn screen(&self) -> PageKey;
    fn confirm_open(&self) -> bool;
}

impl Window for AppWindow {
    type View<'a> = ClipBridge<'a>;
    fn clip(&self) -> ClipBridge<'_> {
        self.global()
    }
    fn screen(&self) -> PageKey {
        self.get_active_page()
    }
    fn confirm_open(&self) -> bool {
        self.get_confirm_kind() != 0
    }
}

#[derive(Clone, Copy)]
pub(in crate::gui) enum Slot {
    Restore,
    Receive,
    Drop,
}

pub(in crate::gui) trait Backend: Send + 'static {
    fn paste(&self) -> Result<Input, String>;
    fn send(&self, repo: &str, items: &[Arc<Item>], token: &AtomicBool) -> Result<(), String>;
    fn check(&self, repo: &str, token: &AtomicBool) -> Result<(), String>;
    fn copy(&self, text: &str, cancel: &AtomicBool, closed: &Mutex<bool>) -> Result<(), String>;
    #[cfg(windows)]
    fn activate_receiver(&self) -> Result<String, String>;
    #[cfg(windows)]
    fn tray_ready(&self) -> Result<bool, String>;
    #[cfg(windows)]
    fn request_receiver(&self, command: &str) -> Result<String, String>;
}

pub(in crate::gui) struct System;

impl Backend for System {
    fn paste(&self) -> Result<Input, String> {
        Input::paste()
    }
    fn send(&self, repo: &str, items: &[Arc<Item>], token: &AtomicBool) -> Result<(), String> {
        transport::send(repo, items, token)
    }
    fn check(&self, repo: &str, token: &AtomicBool) -> Result<(), String> {
        transport::check(repo, token)
    }
    fn copy(&self, text: &str, cancel: &AtomicBool, closed: &Mutex<bool>) -> Result<(), String> {
        transport::write_clipboard(text, cancel, closed)
    }
    #[cfg(windows)]
    fn activate_receiver(&self) -> Result<String, String> {
        jchtools_foundation::app_exit::ControlEndpoint::Background.activate("clipboard")
    }
    #[cfg(windows)]
    fn tray_ready(&self) -> Result<bool, String> {
        use jchtools_foundation::{
            background_runtime::{query_status, Status},
            tool_catalog::CapabilityKey,
        };
        let snapshot = query_status()?;
        Ok(snapshot.mode.resident()
            && snapshot.capabilities.iter().any(|item| {
                item.capability == CapabilityKey::Tray && item.status == Status::Ready
            }))
    }
    #[cfg(windows)]
    fn request_receiver(&self, command: &str) -> Result<String, String> {
        jchtools_foundation::app_exit::ControlEndpoint::Background.request(command)
    }
}

pub(in crate::gui) trait Runtime: 'static {
    type Ui: Window;
    type Io: Backend;
    fn ui(&self) -> Option<Self::Ui>;
    fn io(&self) -> Self::Io;
    fn exit_paused(&self) -> bool;
    #[cfg(windows)]
    fn hide(&self, ui: &Self::Ui) -> bool;
    #[cfg(windows)]
    fn visible(&self, ui: &Self::Ui) -> bool;
    fn receipt_time(&self, start: Instant) -> (DateTime<FixedOffset>, Duration);
    fn stop(&self, timer: Slot);
    fn start(&self, timer: Slot, mode: TimerMode, after: Duration, tick: impl Fn() + 'static);
    fn background<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
        done: impl FnOnce(Result<T, String>) + 'static,
    );
}

pub(in crate::gui) struct SlintRuntime {
    ui: slint::Weak<AppWindow>,
    poll: Timer,
    restore: Timer,
    drop_timer: Timer,
}

impl SlintRuntime {
    pub(super) fn new(ui: &AppWindow) -> Self {
        Self {
            ui: ui.as_weak(),
            poll: Timer::default(),
            restore: Timer::default(),
            drop_timer: Timer::default(),
        }
    }
    fn timer(&self, slot: Slot) -> &Timer {
        match slot {
            Slot::Restore => &self.restore,
            Slot::Receive => &self.poll,
            Slot::Drop => &self.drop_timer,
        }
    }
}

impl Runtime for SlintRuntime {
    type Ui = AppWindow;
    type Io = System;
    fn ui(&self) -> Option<AppWindow> {
        self.ui.upgrade()
    }
    fn io(&self) -> System {
        System
    }
    fn exit_paused(&self) -> bool {
        super::super::exit_paused() || super::super::exit_stopping()
    }
    #[cfg(windows)]
    fn hide(&self, ui: &AppWindow) -> bool {
        super::tray::hide(ui.window())
    }
    #[cfg(windows)]
    fn visible(&self, ui: &AppWindow) -> bool {
        !ui.window().is_minimized() && super::tray::visible(ui.window())
    }
    fn receipt_time(&self, start: Instant) -> (DateTime<FixedOffset>, Duration) {
        (chrono::Local::now().fixed_offset(), start.elapsed())
    }
    fn stop(&self, timer: Slot) {
        self.timer(timer).stop();
    }
    fn start(&self, timer: Slot, mode: TimerMode, after: Duration, tick: impl Fn() + 'static) {
        self.timer(timer).start(mode, after, tick);
    }
    fn background<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
        done: impl FnOnce(Result<T, String>) + 'static,
    ) {
        let (tx, rx) = oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("cross-clipboard".into())
            .spawn(move || {
                let _ = tx.send(job());
            })
            .map(|_| rx);
        let _ = slint::spawn_local(async move {
            done(worker_result(worker).await);
        });
    }
}

async fn worker_result<T>(
    worker: std::io::Result<oneshot::Receiver<Result<T, String>>>,
) -> Result<T, String> {
    match worker {
        Ok(rx) => rx
            .await
            .unwrap_or_else(|_| Err("跨机剪贴板任务意外结束".into())),
        Err(error) => Err(format!("无法启动后台任务：{error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    #[test]
    fn worker_failure_reports_why_the_clipboard_operation_did_not_finish() {
        let mut context = Context::from_waker(Waker::noop());
        let refused = std::io::Error::other("线程资源不足");
        assert_eq!(
            pin!(worker_result::<()>(Err(refused)))
                .as_mut()
                .poll(&mut context),
            Poll::Ready(Err("无法启动后台任务：线程资源不足".into())),
        );

        let (sender, receiver) = oneshot::channel::<Result<(), String>>();
        let mut result = pin!(worker_result(Ok(receiver)));
        assert!(result.as_mut().poll(&mut context).is_pending());
        drop(sender);
        assert_eq!(
            result.as_mut().poll(&mut context),
            Poll::Ready(Err("跨机剪贴板任务意外结束".into())),
        );
    }
}
