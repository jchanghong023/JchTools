//! 当前会话的通知区图标、全局热键和框选窗口。消息循环独立于 Slint 与 ONNX。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::{mpsc, Arc, LazyLock, Mutex};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW, NOTIFY_ICON_MESSAGE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, KillTimer, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer, TrackPopupMenu,
    TranslateMessage, MF_CHECKED, MF_STRING, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, WM_APP,
    WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_HOTKEY, WM_NULL, WM_POWERBROADCAST, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMECHANGE, WM_TIMER, WNDCLASSW,
};

use super::{protocol::wide, update::ClockEvent, Command};
use crate::capture_win;

mod hotkey;
mod icon;

pub(crate) use hotkey::parse_hotkey;
use icon::notification_icon;
const WM_APP_TRAY: u32 = WM_APP + 17;
const WM_APP_CONTROL: u32 = WM_APP + 19;
const ID_ICON_RETRY: usize = 0x5455;
const ICON_RETRY_INTERVAL_MS: u32 = 250;
const ICON_RETRY_LIMIT: u8 = 5;
const ID_ACTIVE: i32 = 0x5453;
const ID_STANDBY: i32 = 0x5454;
const ID_COPY_ACTIVE: i32 = 0x5456;
const ID_COPY_STANDBY: i32 = 0x5457;
static TASKBAR_CREATED: LazyLock<u32> = LazyLock::new(|| {
    // SAFETY: RegisterWindowMessageW 只读取传入的宽字符串；wide() 已追加 NUL 终止符，
    // 临时 Vec 存活至调用结束，注册失败仅返回 0。
    unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) }
});

fn fill<const N: usize>(buffer: &mut [u16; N], value: &str) {
    for (dst, src) in buffer.iter_mut().zip(value.encode_utf16().take(N - 1)) {
        *dst = src;
    }
}

fn notify(hwnd: HWND, message: Option<&str>, hotkey: &str, action: NOTIFY_ICON_MESSAGE) -> bool {
    // SAFETY: NOTIFYICONDATAW 是纯数据结构，全零有效；联合体保持 uTimeout=0，
    // 不设置 uVersion，继续使用原有托盘回调消息格式。
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    let Ok(size) = u32::try_from(size_of::<NOTIFYICONDATAW>()) else {
        return false;
    };
    data.cbSize = size;
    data.hWnd = hwnd;
    data.uID = 1;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_APP_TRAY;
    data.hIcon = notification_icon();
    data.Anonymous.uTimeout = 0;
    if data.hIcon.is_null() && action != NIM_DELETE {
        return false;
    }
    fill(&mut data.szTip, &format!("秒启工具箱后台服务 ({hotkey})"));
    if let Some(message) = message {
        data.uFlags |= NIF_INFO;
        fill(&mut data.szInfo, message);
        fill(&mut data.szInfoTitle, "秒启工具箱 · 截图 OCR");
        data.dwInfoFlags = NIIF_INFO;
    }
    // SAFETY: data 为本函数栈上已填好的 NOTIFYICONDATAW（cbSize 已设置），
    // &raw mut 指针在调用期间独占有效。
    unsafe { Shell_NotifyIconW(action, &raw mut data) != 0 }
}

fn register_tray_icon(hwnd: HWND, hotkey: &str) -> bool {
    if notify(hwnd, None, hotkey, NIM_ADD) {
        return true;
    }
    tracing::warn!(
        event = "ocr_tray_icon_registration_failed",
        error_type = "shell_notify_icon",
        "Shell_NotifyIconW(NIM_ADD) 返回失败，通知区图标尚未注册"
    );
    false
}

fn stop_icon_retry(hwnd: HWND, state: &mut TrayState) {
    // SAFETY: 只取消本线程窗口的自有定时器；尚未设置或已经取消时无副作用。
    unsafe { KillTimer(hwnd, ID_ICON_RETRY) };
    state.icon_retries_left = 0;
}

fn message_loop_requires_cleanup(code: i32) -> bool {
    code <= 0
}

fn cleanup_tray_state(hwnd: HWND, failure: Option<&str>) {
    STATE.with(|slot| {
        if let Some(mut state) = slot.borrow_mut().take() {
            stop_icon_retry(hwnd, &mut state);
            // 保持与投递互斥，直到退出方确认托盘和热键都已经清理。
            let mut queue = state
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.active != 0 {
                // SAFETY: state.active 是本线程成功注册的热键 ID；0 表示未注册。
                unsafe { UnregisterHotKey(hwnd, state.active) };
            }
            if state.copy_active != 0 {
                // SAFETY: 仅释放本线程注册的复制热键。
                unsafe { UnregisterHotKey(hwnd, state.copy_active) };
            }
            // SAFETY: hwnd 与图标 ID 属于本线程创建的通知区图标；删除失败不影响
            // 其余句柄清理。
            notify(hwnd, None, &state.hotkey, NIM_DELETE);
            let _ = queue.take();
            let _ = state.commands.send(Command::TrayStopped);
            if let Some(reason) = failure {
                let _ = state
                    .commands
                    .send(Command::HotkeyUnavailable(reason.to_owned()));
            }
        }
    });
}

enum Control {
    Trigger(super::QueuedTaskSpan),
    Replace(String, mpsc::SyncSender<Result<(), String>>),
    ReplaceCopy(String, mpsc::SyncSender<Result<(), String>>),
    Notice(String),
    #[cfg(feature = "perf-tracing")]
    CopySuccessNotice(CopySuccessNotice),
    Stop(mpsc::SyncSender<()>),
}

/// 通知队列丢弃或投递失败同样留下安全终态；不把通知正文写入性能日志。
#[cfg(feature = "perf-tracing")]
struct CopySuccessNotice {
    message: String,
    span: tracing::Span,
    pending: bool,
}

#[cfg(feature = "perf-tracing")]
impl CopySuccessNotice {
    fn finish(&mut self, result: &'static str) {
        let _entered = self.span.enter();
        tracing::info!(
            target: "perf",
            event = "screenshot_copy_notification_done",
            stage = "success_notification",
            result,
            "截图复制成功通知已结束"
        );
        self.pending = false;
    }
}

#[cfg(feature = "perf-tracing")]
impl Drop for CopySuccessNotice {
    fn drop(&mut self) {
        if self.pending {
            self.finish("unavailable");
        }
    }
}

#[derive(Default)]
struct ControlQueue {
    pending: VecDeque<Control>,
    registered_copy_hotkey: Option<(u32, u32)>,
}

struct TrayState {
    commands: mpsc::Sender<Command>,
    update_clock: Option<mpsc::Sender<ClockEvent>>,
    queue: Arc<Mutex<Option<ControlQueue>>>,
    active: i32,
    hotkey: String,
    copy_active: i32,
    copy_hotkey: String,
    icon_retries_left: u8,
}
thread_local! { static STATE:RefCell<Option<TrayState>>=const { RefCell::new(None) }; }

// P3-31：仅在该测试托盘线程冻结选区交互；不捕获屏幕、不创建遮罩。
#[cfg(test)]
thread_local! {
    static REVIEW_SELECTION: RefCell<Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>> =
        const { RefCell::new(None) };
}

fn capture_selected(state: &mpsc::Sender<Command>, task_span: &tracing::Span) {
    #[cfg(test)]
    if let Some((entered, release)) = REVIEW_SELECTION.with(|slot| slot.borrow_mut().take()) {
        let _ = entered.send(());
        let _ = release.recv();
        let _ = state.send(Command::CancelledSelection);
        return;
    }
    let started = std::time::Instant::now();
    tracing::info!(event = "ocr_capture_started", "开始截图与选区");
    // 完整截图发生在遮罩出现前；旧结果由 Slint 线程先隐藏，服务不主动写图片。
    let mut capture_phase = "capture";
    // 只在屏幕捕获期间进入任务根；用户框选期间保持原诊断上下文。
    let outcome = {
        #[cfg(feature = "perf-tracing")]
        let _entered = task_span.enter();
        capture_win::capture()
    }
    .and_then(|frame| {
        tracing::debug!(
            event = "ocr_screen_capture_completed",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "屏幕截图已取得，仅保留内存"
        );
        capture_phase = "selection";
        tracing::debug!(event = "ocr_selection_started", "开始截图框选");
        capture_win::select(frame, task_span)
    });
    match outcome {
        Ok(Some((image, work))) => {
            tracing::info!(
                event = "ocr_capture_completed",
                result = "selected",
                width = image.width(),
                height = image.height(),
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图选区完成"
            );
            let _ = state.send(Command::Image(image, work));
        }
        Ok(None) => {
            tracing::info!(
                event = "ocr_capture_completed",
                result = "cancelled",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图选区已取消"
            );
            let _ = state.send(Command::CancelledSelection);
        }
        Err(reason) => {
            tracing::warn!(
                event = "ocr_capture_failed",
                stage = capture_phase,
                error_type = "capture",
                reason = %reason,
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图选区失败"
            );
            let _ = state.send(Command::CaptureFailed(reason));
        }
    }
}

/// 执行一次热键替换事务（Control::Replace）：幂等确认、ACTIVE/STANDBY 双 ID
/// 交换与失败回滚，注册/注销事务逻辑原样保留；结果经 response 回执给等待方。
fn replace_hotkey(
    hwnd: HWND,
    name: &str,
    response: &mpsc::SyncSender<Result<(), String>>,
    copy: bool,
) {
    let started = std::time::Instant::now();
    tracing::info!(
        event = "ocr_hotkey_replace_started",
        hotkey = name,
        copy,
        "开始替换截图热键"
    );
    let result = parse_hotkey(name).and_then(|(mods, key)| {
        STATE.with(|slot| {
            let mut slot = slot.borrow_mut();
            let state = slot.as_mut().ok_or_else(|| "托盘服务已退出".to_string())?;
            let (active, current, other, other_active, first, standby) = if copy {
                (
                    state.copy_active,
                    &state.copy_hotkey,
                    &state.hotkey,
                    state.active,
                    ID_COPY_ACTIVE,
                    ID_COPY_STANDBY,
                )
            } else {
                (
                    state.active,
                    &state.hotkey,
                    &state.copy_hotkey,
                    state.copy_active,
                    ID_ACTIVE,
                    ID_STANDBY,
                )
            };
            if other_active != 0 && parse_hotkey(other).ok() == Some((mods, key)) {
                return Err("OCR 与图片复制快捷键不能相同；原快捷键保持有效".into());
            }
            if name == current && active != 0 {
                return Ok(());
            }
            let next = if active == first { standby } else { first };
            // SAFETY: 参数均为句柄、热键 ID 与键值按值传递，hwnd 属于本线程。
            if unsafe { RegisterHotKey(hwnd, next, mods, key) } == 0 {
                let error_code = std::io::Error::last_os_error().raw_os_error();
                tracing::warn!(
                    event = "ocr_hotkey_register_failed",
                    hotkey = name,
                    copy,
                    modifiers = mods,
                    key,
                    error_code,
                    "热键注册失败，保留原热键"
                );
                return Err("快捷键冲突；原快捷键保持有效".into());
            }
            if active != 0
                // SAFETY: 仅释放本线程先前注册的当前用途热键。
                && unsafe { UnregisterHotKey(hwnd, active) } == 0
            {
                let error_code = std::io::Error::last_os_error().raw_os_error();
                tracing::warn!(
                    event = "ocr_hotkey_unregister_failed",
                    hotkey = name,
                    copy,
                    error_code,
                    "原热键注销失败，回滚新热键"
                );
                // SAFETY: 仅按值传递窗口句柄与上一步刚注册的热键 ID。
                unsafe { UnregisterHotKey(hwnd, next) };
                return Err("原快捷键无法注销；设置未更改".into());
            }
            if copy {
                state.copy_active = next;
                state.copy_hotkey = name.into();
                if let Some(queue) = state
                    .queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                {
                    queue.registered_copy_hotkey = Some((mods, key));
                }
            } else {
                state.active = next;
                state.hotkey = name.into();
            }
            notify(hwnd, None, &state.hotkey, NIM_MODIFY);
            Ok(())
        })
    });
    if result.is_ok() {
        tracing::info!(
            event = "ocr_hotkey_replace_completed",
            hotkey = name,
            copy,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图热键替换完成"
        );
    } else {
        tracing::warn!(
            event = "ocr_hotkey_replace_failed",
            hotkey = name,
            copy,
            error_type = "registration",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图热键替换失败，保留原状态"
        );
    }
    let _ = response.send(result);
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == *TASKBAR_CREATED && msg != 0 {
        STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                stop_icon_retry(hwnd, state);
                if !register_tray_icon(hwnd, &state.hotkey) {
                    // SAFETY: hwnd 属于本线程，固定 ID 仅用于图标恢复；由窗口消息泵分发。
                    if unsafe { SetTimer(hwnd, ID_ICON_RETRY, ICON_RETRY_INTERVAL_MS, None) } != 0 {
                        state.icon_retries_left = ICON_RETRY_LIMIT;
                    } else {
                        tracing::error!(
                            event = "ocr_tray_icon_retry_failed",
                            error = %std::io::Error::last_os_error(),
                            "托盘图标恢复定时器创建失败"
                        );
                    }
                }
            }
        });
        return 0;
    }
    match msg {
        WM_POWERBROADCAST | WM_TIMECHANGE | WM_SETTINGCHANGE => {
            // 此窗口是普通顶层窗口（不是 HWND_MESSAGE），可接收系统广播。
            let event = match (msg, u32::try_from(w).ok()) {
                (WM_POWERBROADCAST, Some(PBT_APMSUSPEND)) => Some(ClockEvent::Suspended),
                (WM_POWERBROADCAST, Some(PBT_APMRESUMEAUTOMATIC)) => {
                    Some(ClockEvent::Resumed(std::time::Instant::now()))
                }
                (WM_TIMECHANGE | WM_SETTINGCHANGE, _) => {
                    Some(ClockEvent::Changed(std::time::Instant::now()))
                }
                _ => None,
            };
            if let Some(event) = event {
                STATE.with(|slot| {
                    if let Some(clock) = slot
                        .borrow()
                        .as_ref()
                        .and_then(|state| state.update_clock.as_ref())
                    {
                        let _ = clock.send(event);
                    }
                });
            }
            return if msg == WM_POWERBROADCAST { 1 } else { 0 };
        }
        WM_TIMER if w == ID_ICON_RETRY => {
            STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    if state.icon_retries_left == 0 {
                        return;
                    }
                    state.icon_retries_left -= 1;
                    if register_tray_icon(hwnd, &state.hotkey) {
                        stop_icon_retry(hwnd, state);
                    } else if state.icon_retries_left == 0 {
                        stop_icon_retry(hwnd, state);
                        tracing::error!(
                            event = "ocr_tray_icon_retry_exhausted",
                            retries = ICON_RETRY_LIMIT,
                            "托盘图标注册重试已耗尽，通知区图标仍不可用"
                        );
                    }
                }
            });
            return 0;
        }
        WM_HOTKEY => {
            let command = STATE.with(|slot| {
                slot.borrow().as_ref().and_then(|state| {
                    if state.active != 0 && usize::try_from(state.active) == Ok(w) {
                        Some((state.commands.clone(), Command::CaptureRequested))
                    } else if state.copy_active != 0 && usize::try_from(state.copy_active) == Ok(w)
                    {
                        Some((state.commands.clone(), Command::CopyCaptureRequested))
                    } else {
                        None
                    }
                })
            });
            if let Some((commands, command)) = command {
                tracing::debug!(event = "ocr_hotkey_received", "收到截图热键");
                let _ = commands.send(command);
            }
            return 0;
        }
        WM_APP_TRAY
            if u32::try_from(l)
                .is_ok_and(|message| message == WM_RBUTTONUP || message == WM_RBUTTONDOWN) =>
        {
            // SAFETY: 无参数调用，仅返回菜单句柄，失败时为 null 由下方判空处理。
            let menu = unsafe { CreatePopupMenu() };
            if !menu.is_null() {
                // 每次打开菜单读取当前用户 Run 值，避免设置窗口或外部更改后的旧状态。
                let autostart = super::autostart::autostart_enabled();
                for (id, title) in [
                    (5, "打开主界面"),
                    (1, "截图识别"),
                    (2, "设置"),
                    (3, "开机启动"),
                    (4, "退出"),
                ] {
                    let text = wide(title);
                    let flags = if id == 3 && autostart {
                        MF_CHECKED
                    } else {
                        MF_STRING
                    };
                    // SAFETY: menu 已判空，text 为 wide() 生成的 NUL 结尾宽字符串，指针在调用期间存活。
                    unsafe { AppendMenuW(menu, flags, id, text.as_ptr()) };
                }
                let mut point = POINT::default();
                // SAFETY: point 为栈上已初始化的 POINT，输出指针在调用期间有效。
                unsafe { GetCursorPos(&raw mut point) };
                // SAFETY: 仅按值传递窗口句柄。
                unsafe { SetForegroundWindow(hwnd) };
                // SAFETY: menu 已判空，rect 允许传 null，其余参数按值传递。
                unsafe { TrackPopupMenu(menu, 0, point.x, point.y, 0, hwnd, null()) };
                // 通知区菜单关闭后投递 WM_NULL，按 Win32 要求完成任务切换；
                // 否则第二次打开菜单会立即消失，主界面/设置/退出入口不可用。
                // SAFETY: hwnd 为本线程创建的窗口，WM_NULL 不携带指针或资源。
                unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
                // SAFETY: menu 为本次打开的有效菜单句柄，按值传递，销毁失败仅返回 0。
                unsafe { DestroyMenu(menu) };
            }
            return 0;
        }
        WM_COMMAND => {
            STATE.with(|slot| {
                if let Some(state) = slot.borrow().as_ref() {
                    let command = match w & 0xffff {
                        5 => Some(Command::OpenMain),
                        1 => Some(Command::CaptureRequested),
                        2 => Some(Command::OpenSettings),
                        3 => Some(Command::ToggleAutostart),
                        4 => Some(Command::ExitRequested),
                        _ => None,
                    };
                    if let Some(cmd) = command {
                        let _ = state.commands.send(cmd);
                    }
                }
            });
            return 0;
        }
        WM_APP_CONTROL => {
            let queue = STATE.with(|slot| slot.borrow().as_ref().map(|s| s.queue.clone()));
            if let Some(queue) = queue {
                loop {
                    let control = queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_mut()
                        .and_then(|queue| queue.pending.pop_front());
                    let Some(control) = control else {
                        break;
                    };
                    match control {
                        Control::Trigger(context) => {
                            #[cfg(feature = "perf-tracing")]
                            let diagnostic_span = context.diagnostic.clone();
                            let task_span = context.dequeue();
                            #[cfg(feature = "perf-tracing")]
                            let _entered = diagnostic_span.enter();
                            #[cfg(not(feature = "perf-tracing"))]
                            let _entered = task_span.enter();
                            let sender = STATE
                                .with(|slot| slot.borrow().as_ref().map(|s| s.commands.clone()));
                            if let Some(sender) = sender {
                                capture_selected(&sender, &task_span);
                            }
                        }
                        Control::Replace(name, response) => {
                            replace_hotkey(hwnd, &name, &response, false);
                        }
                        Control::ReplaceCopy(name, response) => {
                            replace_hotkey(hwnd, &name, &response, true);
                        }
                        Control::Notice(message) => {
                            let name = STATE.with(|slot| {
                                slot.borrow()
                                    .as_ref()
                                    .map(|s| s.hotkey.clone())
                                    .unwrap_or_default()
                            });
                            notify(hwnd, Some(&message), &name, NIM_MODIFY);
                        }
                        #[cfg(feature = "perf-tracing")]
                        Control::CopySuccessNotice(mut notice) => {
                            let name = STATE.with(|slot| {
                                slot.borrow()
                                    .as_ref()
                                    .map(|s| s.hotkey.clone())
                                    .unwrap_or_default()
                            });
                            let delivered = {
                                let _entered = notice.span.enter();
                                jchtools_foundation::perf_span!("screenshot_success_notification");
                                notify(hwnd, Some(&notice.message), &name, NIM_MODIFY)
                            };
                            notice.finish(if delivered { "success" } else { "failed" });
                        }
                        Control::Stop(response) => {
                            let _ = crate::capture_win::cancel_selection();
                            // SAFETY: 仅按值传递本线程创建的窗口句柄。
                            if unsafe { DestroyWindow(hwnd) } != 0 {
                                let _ = response.send(());
                            }
                            return 0;
                        }
                    }
                }
            }
            return 0;
        }
        WM_CLOSE => {
            // SAFETY: 仅按值传递本线程创建的窗口句柄。
            unsafe { DestroyWindow(hwnd) };
            return 0;
        }
        WM_DESTROY => {
            cleanup_tray_state(hwnd, None);
            // SAFETY: 仅传递整数退出码，向本线程消息队列投递 WM_QUIT。
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        _ => {}
    }
    // SAFETY: 参数均为按值标量，默认窗口过程只在对应窗口的线程上下文内调用。
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

#[derive(Clone)]
pub(crate) struct TrayHandle {
    hwnd: usize,
    queue: Arc<Mutex<Option<ControlQueue>>>,
}

/// 托盘热键替换回执（S8-01）：2 秒内回执的同步结果，或超时后的迟到回执
/// 通道——排队的替换操作在托盘线程恢复泵消息后仍会执行，超时不得被当作
/// 失败终态，须由调用方持有通道等待迟到回执再裁决。
pub(crate) enum HotkeyReceipt {
    /// 托盘线程在时限内完成并回执。
    Done(Result<(), String>),
    /// 时限内未回执；接管接收端继续等待（有界通道容量 1，托盘稍后的
    /// send 仍会成功入队，不会丢失回执）。
    Late(mpsc::Receiver<Result<(), String>>),
}

impl TrayHandle {
    fn send(&self, command: Control) -> Result<(), ()> {
        let mut slot = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let queue = slot.as_mut().ok_or(())?;
        queue.pending.push_back(command);
        // SAFETY: 仅按值传递本托盘句柄与常量；与死亡清理互斥，避免向复用的句柄投递。
        if unsafe { PostMessageW(self.hwnd as HWND, WM_APP_CONTROL, 0, 0) } == 0 {
            // 持锁期间窗口线程不能取走请求，撤回本次投递而不是留下迟到副作用。
            let _ = queue.pending.pop_back();
            return Err(());
        }
        Ok(())
    }
    /// 成功仅表示已投递；终止由 TrayStopped 通知，不为合法框选设置时限。
    pub(crate) fn trigger(&self, span: tracing::Span) -> Result<(), ()> {
        self.send(Control::Trigger(super::QueuedTaskSpan::new(span, "tray")))
    }
    /// 请求当前冻结框选结束；服务取消/退出路径可在不阻塞托盘线程的情况下调用。
    pub(crate) fn cancel_selection() -> bool {
        crate::capture_win::cancel_selection()
    }
    pub(crate) fn notice(&self, text: impl Into<String>) {
        let _ = self.send(Control::Notice(text.into()));
    }
    #[cfg(feature = "perf-tracing")]
    pub(crate) fn notice_copy_success(&self, message: String, span: tracing::Span) {
        let _ = self.send(Control::CopySuccessNotice(CopySuccessNotice {
            message,
            span,
            pending: true,
        }));
    }
    /// 请求替换热键：等待 2 秒；超时不报失败，改为交出迟到回执通道（S8-01）。
    pub(crate) fn replace(&self, name: String) -> HotkeyReceipt {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.send(Control::Replace(name, tx)).is_err() {
            return HotkeyReceipt::Done(Err("托盘服务已退出或无法投递热键更新".into()));
        }
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(result) => HotkeyReceipt::Done(result),
            Err(_) => HotkeyReceipt::Late(rx),
        }
    }
    pub(super) fn replace_copy(&self, name: String) -> HotkeyReceipt {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.send(Control::ReplaceCopy(name, tx)).is_err() {
            return HotkeyReceipt::Done(Err("托盘服务已退出或无法投递图片复制热键更新".into()));
        }
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(result) => HotkeyReceipt::Done(result),
            Err(_) => HotkeyReceipt::Late(rx),
        }
    }
    /// 只有已保存的组合与实际注册组合一致时，才显示复制可用。
    pub(super) fn copy_available(&self, hotkey: &str) -> bool {
        let Ok(keys) = parse_hotkey(hotkey) else {
            return false;
        };
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|queue| queue.registered_copy_hotkey == Some(keys))
    }
    #[cfg(test)]
    pub(super) fn is_available(&self) -> bool {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }
    /// 只排队替换、不等待回执（S8-01 回执超时后的自愈路径：FIFO 重排当前
    /// 期望的热键；托盘侧对「已是当前热键」的替换直接回成功，幂等）。
    pub(crate) fn replace_detached(&self, name: String) {
        let (tx, _rx) = mpsc::sync_channel(1);
        let _ = self.send(Control::Replace(name, tx));
    }
    pub(super) fn stop(&self) -> Result<(), String> {
        let _ = Self::cancel_selection();
        let (tx, rx) = mpsc::sync_channel(1);
        if self.send(Control::Stop(tx)).is_ok()
            && rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok()
        {
            return Ok(());
        }
        if self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            Ok(())
        } else {
            Err("通知区图标与截图热键尚未确认清理".into())
        }
    }
}

#[cfg(test)]
impl TrayHandle {
    #[rustfmt::skip]
    #[warn(
        warnings,
        unused_must_use,
        unreachable_patterns,
        unreachable_pub,
        unused_variables,
        rust_2018_idioms,
        explicit_outlives_requirements,
        elided_lifetimes_in_paths,
        single_use_lifetimes
    )]
    pub(super) fn for_test() -> Self {
        Self {
            hwnd: 0,
            queue: Arc::new(Mutex::new(Some(ControlQueue::default()))),
        }
    }
}

#[cfg(test)]
mod review;
#[cfg(test)]
pub(super) use review::ReviewTray;

pub(super) fn start(
    sender: mpsc::Sender<Command>,
    hotkey: String,
    copy_hotkey: String,
    autostart: bool,
    update_clock: Option<mpsc::Sender<ClockEvent>>,
) -> Result<TrayHandle, String> {
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let span = tracing::Span::current();
    std::thread::spawn(move || {
        let _entered = span.enter();
        let started = std::time::Instant::now();
        tracing::info!(event = "ocr_tray_started", "开始初始化截图托盘");
        let class_name = wide("JchToolsSnapOcrTray");
        // SAFETY: 模块名传 null 表示取当前进程可执行文件的句柄，不解引用任何指针。
        let instance = unsafe { GetModuleHandleW(null()) };
        let wnd = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
        };
        // SAFETY: wnd 为栈上已填好的 WNDCLASSW，其 lpszClassName 指向仍存活的 class_name（NUL 结尾宽字符串）。
        if unsafe { RegisterClassW(&raw const wnd) } == 0 {
            tracing::error!(
                event = "ocr_tray_failed",
                stage = "register_class",
                error_type = "win32",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "托盘窗口类型注册失败"
            );
            let _ = ready_tx.send(Err("托盘窗口类型注册失败".into()));
            return;
        }
        // SAFETY: class 与 title 均指向仍存活的 class_name（NUL 结尾宽字符串），
        // 其余句柄为 null 或当前实例句柄，lpParam 为 null。
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null_mut(),
            )
        };
        if hwnd.is_null() {
            tracing::error!(
                event = "ocr_tray_failed",
                stage = "create_window",
                error_type = "win32",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "托盘窗口创建失败"
            );
            let _ = ready_tx.send(Err("托盘消息窗口创建失败".into()));
            return;
        }
        let (modifiers, key) = match parse_hotkey(&hotkey) {
            Ok(keys) => keys,
            Err(reason) => {
                tracing::error!(
                    event = "ocr_tray_failed",
                    stage = "parse_hotkey",
                    error_type = "invalid_hotkey",
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "托盘热键配置无效"
                );
                let _ = ready_tx.send(Err(reason));
                // SAFETY: 仅按值传递本线程刚创建的窗口句柄，销毁失败仅返回非零。
                unsafe { DestroyWindow(hwnd) };
                return;
            }
        };
        // SAFETY: 参数均为句柄、热键 ID 与键值按值传递，hwnd 属于本线程。
        let hotkey_registered = unsafe { RegisterHotKey(hwnd, ID_ACTIVE, modifiers, key) } != 0;
        if !hotkey_registered {
            tracing::warn!(
                event = "ocr_hotkey_unavailable",
                stage = "initial_registration",
                error_type = "registration",
                "截图热键不可用，后台仍运行"
            );
            let _ = sender.send(Command::HotkeyUnavailable(
                "快捷键被占用，请在截图 OCR 页设置其他组合；后台服务仍在运行".into(),
            ));
        }
        let copy_keys = parse_hotkey(&copy_hotkey)
            .ok()
            .filter(|keys| *keys != (modifiers, key));
        let copy_hotkey_registered = copy_keys.is_some_and(|(mods, key)| {
            // SAFETY: 注册本线程窗口独有的复制热键 ID。
            unsafe { RegisterHotKey(hwnd, ID_COPY_ACTIVE, mods, key) != 0 }
        });
        if !copy_hotkey_registered {
            let _ = sender.send(Command::HotkeyUnavailable(
                "图片复制快捷键冲突或注册失败，请在截图 OCR 页修改；OCR 设置保持不变".into(),
            ));
        }
        let queue = Arc::new(Mutex::new(Some(ControlQueue {
            registered_copy_hotkey: copy_keys.filter(|_| copy_hotkey_registered),
            ..ControlQueue::default()
        })));
        STATE.with(|slot| {
            *slot.borrow_mut() = Some(TrayState {
                commands: sender,
                update_clock,
                queue: queue.clone(),
                active: if hotkey_registered { ID_ACTIVE } else { 0 },
                hotkey: hotkey.clone(),
                copy_active: if copy_hotkey_registered {
                    ID_COPY_ACTIVE
                } else {
                    0
                },
                copy_hotkey,
                icon_retries_left: 0,
            });
        });
        let mut icon_registered = register_tray_icon(hwnd, &hotkey);
        for _ in 0..ICON_RETRY_LIMIT {
            let interval = std::time::Duration::from_millis(u64::from(ICON_RETRY_INTERVAL_MS));
            if icon_registered || started.elapsed() + interval >= std::time::Duration::from_secs(5)
            {
                break;
            }
            // 仅初始化阶段等待；最多五次，且不越过调用方原有的五秒初始化预算。
            std::thread::sleep(interval);
            icon_registered = register_tray_icon(hwnd, &hotkey);
        }
        if !icon_registered {
            tracing::error!(
                event = "ocr_tray_failed",
                stage = "notify_icon",
                error_type = "win32",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "托盘图标创建失败，有限注册重试已结束"
            );
            let _ = ready_tx.send(Err("通知区图标创建失败；截图服务未启动".into()));
            // SAFETY: 仅按值传递本线程刚创建的窗口句柄，销毁失败仅返回非零。
            unsafe { DestroyWindow(hwnd) };
            return;
        }
        if !autostart && hotkey_registered {
            let _ = notify(
                hwnd,
                Some(&format!("已启动，按 {hotkey} 截图")),
                &hotkey,
                NIM_MODIFY,
            );
        }
        tracing::info!(
            event = "ocr_tray_ready",
            hotkey_registered,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图托盘就绪"
        );
        let _ = ready_tx.send(Ok(TrayHandle {
            hwnd: hwnd as usize,
            queue,
        }));
        loop {
            // SAFETY: MSG 为纯数据 C 结构体，全零是有效初始值，字段随后由 GetMessageW 填写。
            let mut msg = unsafe { std::mem::zeroed::<MSG>() };
            // SAFETY: msg 为栈上有效输出缓冲，指针在调用期间有效；hwnd 传 null 表示取本线程全部消息。
            let code = unsafe { GetMessageW(&raw mut msg, null_mut(), 0, 0) };
            if message_loop_requires_cleanup(code) {
                if code < 0 {
                    tracing::error!(
                        event = "ocr_tray_failed",
                        stage = "message_loop",
                        error_type = "win32",
                        "托盘消息循环失败"
                    );
                    cleanup_tray_state(hwnd, Some("托盘消息循环失败；快捷键与托盘已清理"));
                } else {
                    cleanup_tray_state(hwnd, None);
                }
                break;
            }
            // SAFETY: msg 已由 GetMessageW 填成有效消息结构，只读指针在调用期间有效。
            unsafe { TranslateMessage(&raw const msg) };
            // SAFETY: msg 为同一有效消息结构，只读指针在调用期间有效。
            unsafe { DispatchMessageW(&raw const msg) };
        }
        tracing::info!(event = "ocr_tray_stopped", "截图托盘线程已停止");
    });
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| "托盘初始化超时".to_string())?
}

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests;
