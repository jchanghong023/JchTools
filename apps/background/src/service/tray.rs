//! 当前会话的通知区图标、全局热键和框选窗口。消息循环独立于 Slint 与 ONNX。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Mutex};

use windows_sys::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, WPARAM};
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
    TranslateMessage, HICON, HMENU, MF_CHECKED, MF_STRING, MSG, PBT_APMRESUMEAUTOMATIC,
    PBT_APMSUSPEND, TIMERPROC, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE,
    WM_DESTROY, WM_HOTKEY, WM_NULL,
    WM_LBUTTONUP, WM_POWERBROADCAST, WM_RBUTTONUP, WM_TIMECHANGE, WM_TIMER,
    WNDCLASSW,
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
static TASKBAR_CREATED: LazyLock<u32> =
    LazyLock::new(|| register_taskbar_created(RegisterWindowMessageW));

fn register_taskbar_created(register: unsafe extern "system" fn(*const u16) -> u32) -> u32 {
    // SAFETY: RegisterWindowMessageW 只读取传入的宽字符串；wide() 已追加 NUL 终止符，
    // 临时 Vec 存活至调用结束，注册失败仅返回 0。
    unsafe { register(wide("TaskbarCreated").as_ptr()) }
}

fn fill<const N: usize>(buffer: &mut [u16; N], value: &str) {
    let mut remaining = &mut buffer[..N.saturating_sub(1)];
    for character in value.chars() {
        // 超出固定缓冲区时保留有效 UTF-16 前缀，不拆开单个字符的代理对。
        let Some((target, rest)) = remaining.split_at_mut_checked(character.len_utf16()) else {
            break;
        };
        let _ = character.encode_utf16(target);
        remaining = rest;
    }
}

trait TrayPlatform {
    type Frame;

    fn icon(&self) -> HICON;
    fn notify(&self, action: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool;
    fn register(&self, hwnd: HWND, id: i32, mods: u32, key: u32) -> Result<(), std::io::Error>;
    fn unregister(&self, hwnd: HWND, id: i32) -> Result<(), std::io::Error>;
    fn route_to_recorder(&self, copy: bool) -> bool;
    fn set_retry_timer(&self, hwnd: HWND) -> Result<(), std::io::Error>;
    fn kill_retry_timer(&self, hwnd: HWND);
    fn capture(&self) -> Result<Self::Frame, String>;
    fn select(
        &self,
        frame: Self::Frame,
        span: &tracing::Span,
        cancelled: &AtomicBool,
    ) -> Result<capture_win::SelectedImage, String>;
    fn cancel_selection(&self);
    fn destroy(&self, hwnd: HWND) -> bool;
    fn quit(&self);
    fn menu(&self, hwnd: HWND) -> i32;
}

struct WindowsTray {
    recorder: fn(bool) -> bool,
    icon: fn() -> HICON,
    shell: unsafe extern "system" fn(NOTIFY_ICON_MESSAGE, *const NOTIFYICONDATAW) -> i32,
    register: unsafe extern "system" fn(HWND, i32, u32, u32) -> i32,
    unregister: unsafe extern "system" fn(HWND, i32) -> i32,
    set_timer: unsafe extern "system" fn(HWND, usize, u32, TIMERPROC) -> usize,
    kill_timer: unsafe extern "system" fn(HWND, usize) -> i32,
}

const SYSTEM_TRAY: WindowsTray = WindowsTray {
    recorder: route_registered_shortcut,
    icon: notification_icon,
    shell: Shell_NotifyIconW,
    register: RegisterHotKey,
    unregister: UnregisterHotKey,
    set_timer: SetTimer,
    kill_timer: KillTimer,
};

fn route_registered_shortcut(copy: bool) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetPropW, SetPropW};

    let Ok(names) = jchtools_assets::snap_ocr_assets::RecorderProperties::current() else {
        tracing::error!(event = "snap_recorder_identity_failed", "无法确定本安装录制窗口标识");
        return false;
    };
    // 只向本安装的前台录制窗口返回代号，不注销热键，也不跨进程传递指针或按键内容。
    // SAFETY: 属性名静态且以 NUL 结尾；窗口失效时这些调用返回空值或失败。
    unsafe {
        let window = GetForegroundWindow();
        if window.is_null() {
            return false;
        }
        let session = GetPropW(window, names.recording.as_ptr()) as usize;
        if session == 0 {
            return false;
        }
        let reply = session | usize::from(copy);
        if SetPropW(window, names.recorded.as_ptr(), reply as _) == 0 {
            tracing::error!(
                event = "snap_recorder_reply_failed",
                error = %std::io::Error::last_os_error(),
                "无法回送截图热键，已阻止此次截图"
            );
        } else {
            tracing::debug!(event = "snap_recorder_replied", copy, "已回送截图热键");
        }
        true
    }
}

impl TrayPlatform for WindowsTray {
    type Frame = capture_win::CaptureFrame;

    fn route_to_recorder(&self, copy: bool) -> bool {
        (self.recorder)(copy)
    }

    fn icon(&self) -> HICON {
        (self.icon)()
    }

    fn notify(&self, action: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
        // SAFETY: data 的 cbSize 已设置，指针在调用期间独占有效。
        unsafe { (self.shell)(action, data) != 0 }
    }

    fn register(&self, hwnd: HWND, id: i32, mods: u32, key: u32) -> Result<(), std::io::Error> {
        // SAFETY: hwnd 属于本线程，ID、修饰键和键值按值传递。
        win32_success(unsafe { (self.register)(hwnd, id, mods, key) } != 0)
    }

    fn unregister(&self, hwnd: HWND, id: i32) -> Result<(), std::io::Error> {
        // SAFETY: 仅释放本线程注册的热键。
        win32_success(unsafe { (self.unregister)(hwnd, id) } != 0)
    }

    fn set_retry_timer(&self, hwnd: HWND) -> Result<(), std::io::Error> {
        // SAFETY: hwnd 属于本线程，固定 ID 仅用于图标恢复，由窗口消息泵分发。
        win32_success(
            unsafe { (self.set_timer)(hwnd, ID_ICON_RETRY, ICON_RETRY_INTERVAL_MS, None) } != 0,
        )
    }

    fn kill_retry_timer(&self, hwnd: HWND) {
        // SAFETY: 只取消本线程窗口的自有定时器；已取消时无副作用。
        unsafe { (self.kill_timer)(hwnd, ID_ICON_RETRY) };
    }

    fn capture(&self) -> Result<Self::Frame, String> {
        capture_win::capture()
    }

    fn select(
        &self,
        frame: Self::Frame,
        span: &tracing::Span,
        cancelled: &AtomicBool,
    ) -> Result<capture_win::SelectedImage, String> {
        capture_win::select(frame, span, cancelled)
    }

    fn cancel_selection(&self) {
        let _ = capture_win::cancel_selection();
    }

    fn destroy(&self, hwnd: HWND) -> bool {
        // SAFETY: 仅按值传递本线程创建的窗口句柄。
        unsafe { DestroyWindow(hwnd) != 0 }
    }

    fn quit(&self) {
        // SAFETY: 仅传递整数退出码，向本线程消息队列投递 WM_QUIT。
        unsafe { PostQuitMessage(0) };
    }

    fn menu(&self, hwnd: HWND) -> i32 {
        show_menu(hwnd, &SYSTEM_MENU)
    }
}

fn win32_success(success: bool) -> Result<(), std::io::Error> {
    if success {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn notify(
    platform: &impl TrayPlatform,
    hwnd: HWND,
    message: Option<&str>,
    hotkey: &str,
    action: NOTIFY_ICON_MESSAGE,
) -> bool {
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
    data.hIcon = platform.icon();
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
    platform.notify(action, &data)
}

fn register_tray_icon(platform: &impl TrayPlatform, hwnd: HWND, hotkey: &str) -> bool {
    if notify(platform, hwnd, None, hotkey, NIM_ADD) {
        return true;
    }
    tracing::warn!(
        event = "ocr_tray_icon_registration_failed",
        error_type = "shell_notify_icon",
        "Shell_NotifyIconW(NIM_ADD) 返回失败，通知区图标尚未注册"
    );
    false
}

fn stop_icon_retry(platform: &impl TrayPlatform, hwnd: HWND, state: &mut TrayState) {
    platform.kill_retry_timer(hwnd);
    state.icon_retries_left = 0;
}

fn message_loop_requires_cleanup(code: i32) -> bool {
    code <= 0
}

/// 图标重试计数推进：成功登记或计数耗尽归零（调用方据此停表），
/// 未登记且仍有余量时递减继续。
fn next_icon_retries_left(retries_left: u8, registered: bool) -> u8 {
    if retries_left == 0 || registered {
        0
    } else {
        retries_left - 1
    }
}

fn cleanup_tray_state(platform: &impl TrayPlatform, hwnd: HWND, failure: Option<&str>) -> bool {
    STATE.with(|slot| {
        let Some(mut state) = slot.borrow_mut().take() else {
            return false;
        };
        stop_icon_retry(platform, hwnd, &mut state);
        // 保持与投递互斥，直到退出方确认托盘和热键都已经清理。
        let mut queue = state
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active != 0 {
            let _ = platform.unregister(hwnd, state.active);
        }
        if state.copy_active != 0 {
            let _ = platform.unregister(hwnd, state.copy_active);
        }
        // 删除图标失败不影响其余句柄清理。
        notify(platform, hwnd, None, &state.hotkey, NIM_DELETE);
        let _ = queue.take();
        let _ = state.commands.send(Command::TrayStopped);
        if let Some(reason) = failure {
            let _ = state
                .commands
                .send(Command::HotkeyUnavailable(reason.to_owned()));
        }
        true
    })
}

pub(super) type HotkeyPersistence = Box<dyn FnOnce() -> Result<(), String> + Send>;

enum Control {
    Trigger(super::QueuedTaskSpan, Arc<AtomicBool>),
    Replace {
        name: String,
        copy: bool,
        persist: HotkeyPersistence,
        response: mpsc::SyncSender<Result<(), String>>,
        span: tracing::Span,
    },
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
    selection_cancelled: Option<Arc<AtomicBool>>,
    pending: VecDeque<Control>,
    busy_hint: Option<&'static str>,
    registered_copy_hotkey: Option<(u32, u32)>,
    registered_ocr_hotkey: Option<(u32, u32)>,
}

type SharedQueue = Arc<Mutex<Option<ControlQueue>>>;

struct TrayState {
    commands: mpsc::Sender<Command>,
    update_clock: Option<mpsc::Sender<ClockEvent>>,
    queue: SharedQueue,
    active: i32,
    hotkey: String,
    copy_active: i32,
    copy_hotkey: String,
    icon_retries_left: u8,
}
thread_local! { static STATE:RefCell<Option<TrayState>>=const { RefCell::new(None) }; }

fn capture_selected(
    platform: &impl TrayPlatform,
    state: &mpsc::Sender<Command>,
    task_span: &tracing::Span,
    cancelled: &AtomicBool,
) {
    let started = std::time::Instant::now();
    tracing::info!(event = "ocr_capture_started", "开始截图与选区");
    // 完整截图发生在遮罩出现前；旧结果由 Slint 线程先隐藏，服务不主动写图片。
    let mut capture_phase = "capture";
    // 只在屏幕捕获期间进入任务根；用户框选期间保持原诊断上下文。
    let outcome = {
        #[cfg(feature = "perf-tracing")]
        let _entered = task_span.enter();
        if cancelled.load(Ordering::Acquire) {
            Ok(None)
        } else {
            platform.capture().map(Some)
        }
    }
    .and_then(|frame| {
        let Some(frame) = frame.filter(|_| !cancelled.load(Ordering::Acquire)) else {
            return Ok(None);
        };
        tracing::debug!(
            event = "ocr_screen_capture_completed",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "屏幕截图已取得，仅保留内存"
        );
        capture_phase = "selection";
        tracing::debug!(event = "ocr_selection_started", "开始截图框选");
        platform.select(frame, task_span, cancelled)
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

/// 只有候选注册和持久化都成功才切换 ACTIVE/STANDBY；失败时旧键从未释放。
fn replace_hotkey(
    platform: &impl TrayPlatform,
    hwnd: HWND,
    name: &str,
    response: &mpsc::SyncSender<Result<(), String>>,
    copy: bool,
    persist: impl FnOnce() -> Result<(), String>,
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
                    &mut state.copy_hotkey,
                    &state.hotkey,
                    state.active,
                    ID_COPY_ACTIVE,
                    ID_COPY_STANDBY,
                )
            } else {
                (
                    state.active,
                    &mut state.hotkey,
                    &state.copy_hotkey,
                    state.copy_active,
                    ID_ACTIVE,
                    ID_STANDBY,
                )
            };
            if other_active != 0 && parse_hotkey(other).ok() == Some((mods, key)) {
                return Err("OCR 与图片复制快捷键不能相同；原快捷键保持有效".into());
            }
            if active != 0
                && (name == current.as_str() || parse_hotkey(current).ok() == Some((mods, key)))
            {
                // 规范化后相同的键不重新注册，但可能仍需保存图片上限或显示名。
                persist()?;
                if name != current.as_str() {
                    name.clone_into(current);
                    if !copy {
                        notify(platform, hwnd, None, current, NIM_MODIFY);
                    }
                }
                return Ok(());
            }
            let next = if active == first { standby } else { first };
            if let Err(error) = platform.register(hwnd, next, mods, key) {
                let error_code = error.raw_os_error();
                tracing::warn!(
                    event = "ocr_hotkey_register_failed",
                    hotkey = name,
                    copy,
                    modifiers = mods,
                    key,
                    error_code,
                    previous_registered = active != 0,
                    "热键注册失败，设置未更改"
                );
                return Err(if !copy && active == 0 {
                    "截图识别快捷键注册失败；请尝试其他组合".into()
                } else {
                    "快捷键冲突；原快捷键保持有效".into()
                });
            }
            if let Err(reason) = persist() {
                if let Err(error) = platform.unregister(hwnd, next) {
                    tracing::warn!(
                        event = "ocr_hotkey_unregister_failed", id = next, copy,
                        error_code = error.raw_os_error(), "候选热键注销失败，不允许触发截图"
                    );
                }
                return Err(reason);
            }
            if active != 0 {
                if let Err(error) = platform.unregister(hwnd, active) {
                    tracing::warn!(
                        event = "ocr_hotkey_unregister_failed", id = active, copy,
                        error_code = error.raw_os_error(), "旧热键注销失败，不再允许触发截图"
                    );
                }
            }
            name.clone_into(current);
            if copy {
                state.copy_active = next;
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
                if let Some(queue) = state
                    .queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                {
                    queue.registered_ocr_hotkey = Some((mods, key));
                }
            }
            notify(platform, hwnd, None, &state.hotkey, NIM_MODIFY);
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
    // SAFETY: wnd_proc 由当前窗口线程调用，未处理的消息交系统默认窗口过程。
    unsafe {
        route_window_message(
            &SYSTEM_TRAY,
            *TASKBAR_CREATED,
            DefWindowProcW,
            hwnd,
            msg,
            w,
            l,
        )
    }
}

type DefaultWindowProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

unsafe fn route_window_message(
    platform: &impl TrayPlatform,
    taskbar_created: u32,
    fallback: DefaultWindowProc,
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    dispatch(platform, taskbar_created, hwnd, msg, w, l).unwrap_or_else(|| {
        // SAFETY: 调用方保证 fallback 可处理此窗口线程收到的原生消息。
        unsafe { fallback(hwnd, msg, w, l) }
    })
}

fn dispatch(
    platform: &impl TrayPlatform,
    taskbar_created: u32,
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> Option<LRESULT> {
    if msg == taskbar_created && msg != 0 {
        STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                stop_icon_retry(platform, hwnd, state);
                let registered = register_tray_icon(platform, hwnd, &state.hotkey);
                if !registered {
                    match platform.set_retry_timer(hwnd) {
                        Ok(()) => state.icon_retries_left = ICON_RETRY_LIMIT,
                        Err(error) => tracing::error!(
                            event = "ocr_tray_icon_retry_failed",
                            error = %error,
                            "托盘图标恢复定时器创建失败"
                        ),
                    }
                }
                super::runtime::publish_tray(registered, state.icon_retries_left > 0);
            }
        });
        return Some(0);
    }
    Some(match msg {
        WM_POWERBROADCAST | WM_TIMECHANGE => {
            // 此窗口是普通顶层窗口（不是 HWND_MESSAGE），可接收系统广播。
            let event = match (msg, u32::try_from(w).ok()) {
                (WM_POWERBROADCAST, Some(PBT_APMSUSPEND)) => Some(ClockEvent::Suspended),
                (WM_POWERBROADCAST, Some(PBT_APMRESUMEAUTOMATIC)) => {
                    Some(ClockEvent::Resumed(std::time::Instant::now()))
                }
                (WM_TIMECHANGE, _) => {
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
            if msg == WM_POWERBROADCAST {
                1
            } else {
                0
            }
        }
        WM_TIMER if w == ID_ICON_RETRY => {
            STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    if state.icon_retries_left == 0 {
                        return;
                    }
                    let registered = register_tray_icon(platform, hwnd, &state.hotkey);
                    state.icon_retries_left =
                        next_icon_retries_left(state.icon_retries_left, registered);
                    super::runtime::publish_tray(registered, state.icon_retries_left > 0);
                    if state.icon_retries_left == 0 {
                        stop_icon_retry(platform, hwnd, state);
                        if !registered {
                            tracing::error!(
                                event = "ocr_tray_icon_retry_exhausted",
                                retries = ICON_RETRY_LIMIT,
                                "托盘图标注册重试已耗尽，通知区图标仍不可用"
                            );
                        }
                    }
                }
            });
            0
        }
        WM_HOTKEY => {
            STATE.with(|slot| {
                if let Some(state) = slot.borrow().as_ref() {
                    let command = if state.active != 0 && usize::try_from(state.active) == Ok(w) {
                        Some(Command::CaptureRequested)
                    } else if state.copy_active != 0 && usize::try_from(state.copy_active) == Ok(w) {
                        Some(Command::CopyCaptureRequested)
                    } else {
                        None
                    };
                    if let Some(command) = command {
                        if !platform.route_to_recorder(matches!(command, Command::CopyCaptureRequested)) {
                            let _ = forward_tray_action(platform, hwnd, state, command);
                        }
                    }
                }
            });
            0
        }
        WM_APP_TRAY if l == WM_LBUTTONUP as LPARAM || l == WM_RBUTTONUP as LPARAM => {
            // 菜单会运行嵌套消息循环；返回后才借用托盘状态，直接处理选择，不再等 WM_COMMAND。
            let selected = if l == WM_LBUTTONUP as LPARAM { 5 } else { platform.menu(hwnd) };
            let command = match selected {
                5 => Command::OpenMain,
                1 => Command::CaptureRequested,
                2 => Command::OpenSettings,
                3 => Command::ToggleAutostart,
                4 => Command::ExitRequested,
                _ => return Some(0),
            };
            let delivered = STATE.with(|slot| slot.borrow().as_ref()
                .is_some_and(|state| forward_tray_action(platform, hwnd, state, command)));
            tracing::info!(event = "tray_action_selected", selected, delivered,
                source = if l == WM_LBUTTONUP as LPARAM { "click" } else { "menu" });
            0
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
                        Control::Trigger(context, cancelled) => {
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
                                capture_selected(platform, &sender, &task_span, &cancelled);
                            }
                        }
                        Control::Replace { name, copy, persist, response, span } => {
                            let _entered = span.enter();
                            replace_hotkey(platform, hwnd, &name, &response, copy, persist);
                        }
                        Control::Notice(message) => {
                            let name = STATE.with(|slot| {
                                slot.borrow()
                                    .as_ref()
                                    .map(|s| s.hotkey.clone())
                                    .unwrap_or_default()
                            });
                            notify(platform, hwnd, Some(&message), &name, NIM_MODIFY);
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
                                notify(platform, hwnd, Some(&notice.message), &name, NIM_MODIFY)
                            };
                            notice.finish(if delivered { "success" } else { "failed" });
                        }
                        Control::Stop(response) => {
                            platform.cancel_selection();
                            if platform.destroy(hwnd) {
                                let _ = response.send(());
                            }
                            return Some(0);
                        }
                    }
                }
            }
            0
        }
        WM_CLOSE => {
            platform.destroy(hwnd);
            0
        }
        WM_DESTROY => {
            cleanup_tray_state(platform, hwnd, None);
            platform.quit();
            0
        }
        _ => return None,
    })
}

type TrackMenu = unsafe extern "system" fn(
    HMENU,
    u32,
    i32,
    i32,
    i32,
    HWND,
    *const windows_sys::Win32::Foundation::RECT,
) -> i32;
type PostWindowMessage = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> i32;

struct MenuApi {
    create: unsafe extern "system" fn() -> HMENU,
    append: unsafe extern "system" fn(HMENU, u32, usize, *const u16) -> i32,
    cursor: unsafe extern "system" fn(*mut POINT) -> i32,
    foreground: unsafe extern "system" fn(HWND) -> i32,
    track: TrackMenu,
    post: PostWindowMessage,
    destroy: unsafe extern "system" fn(HMENU) -> i32,
    autostart: fn() -> bool,
}

const SYSTEM_MENU: MenuApi = MenuApi {
    create: CreatePopupMenu,
    append: AppendMenuW,
    cursor: GetCursorPos,
    foreground: SetForegroundWindow,
    track: TrackPopupMenu,
    post: PostMessageW,
    destroy: DestroyMenu,
    autostart: super::runtime::autostart_enabled,
};

fn show_menu(hwnd: HWND, api: &MenuApi) -> i32 {
    // SAFETY: 无参数调用，仅返回菜单句柄，失败时为 null。
    let menu = unsafe { (api.create)() };
    if menu.is_null() {
        tracing::warn!(event = "tray_menu_create_failed", error = %std::io::Error::last_os_error());
        return 0;
    }
    // 每次打开菜单读取当前用户 Run 值，避免设置窗口或外部更改后的旧状态。
    let autostart = (api.autostart)();
    for (id, title, flags) in menu_items(autostart) {
        let text = wide(title);
        // SAFETY: menu 非空，text 是调用期间有效的 NUL 结尾宽字符串。
        unsafe { (api.append)(menu, flags, id, text.as_ptr()) };
    }
    let mut point = POINT::default();
    // SAFETY: point 是栈上输出缓冲。
    unsafe { (api.cursor)(&raw mut point) };
    // SAFETY: 仅按值传递窗口句柄。
    unsafe { (api.foreground)(hwnd) };
    let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
    // SAFETY: menu 非空，rect 可为 null。同步返回所选命令，取消不发送任何动作。
    let selected = unsafe { (api.track)(menu, flags, point.x, point.y, 0, hwnd, null()) };
    // 菜单关闭后按 Win32 要求投递 WM_NULL；否则再次打开会立即消失。
    // SAFETY: 消息不携带指针或资源。
    unsafe { (api.post)(hwnd, WM_NULL, 0, 0) };
    // SAFETY: menu 为本次打开的有效句柄。
    unsafe { (api.destroy)(menu) };
    selected
}

fn menu_items(autostart: bool) -> impl Iterator<Item = (usize, &'static str, u32)> {
    [
        (5, "打开主界面"),
        (1, "截图识别"),
        (2, "设置"),
        (3, "开机启动"),
        (4, "退出"),
    ]
    .into_iter()
    .map(move |(id, title)| {
        let flags = if id == 3 && autostart {
            MF_CHECKED
        } else {
            MF_STRING
        };
        (id, title, flags)
    })
}

#[derive(Clone)]
pub(crate) struct TrayHandle {
    hwnd: usize,
    queue: SharedQueue,
    post_control: fn(usize) -> bool,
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

fn forward_tray_action(
    platform: &impl TrayPlatform,
    hwnd: HWND,
    state: &TrayState,
    command: Command,
) -> bool {
    if matches!(command, Command::CaptureRequested | Command::CopyCaptureRequested) {
        let busy = state.queue.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|queue| queue.busy_hint);
        if let Some(hint) = busy {
            tracing::info!(event = "ocr_capture_skipped", reason = "already_running", stage = hint);
            notify(platform, hwnd, Some(hint), &state.hotkey, NIM_MODIFY);
            return false;
        }
    }
    state.commands.send(command).is_ok()
}

impl TrayHandle {
    pub(super) fn publish_busy_hint(&self, hint: Option<&'static str>) {
        if let Some(queue) = self.queue.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            queue.busy_hint = hint;
        }
    }

    fn send(&self, command: Control) -> Result<(), ()> {
        let mut slot = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let queue = slot.as_mut().ok_or(())?;
        queue.pending.push_back(command);
        if !(self.post_control)(self.hwnd) {
            // 持锁期间窗口线程不能取走请求，撤回本次投递而不是留下迟到副作用。
            let _ = queue.pending.pop_back();
            return Err(());
        }
        // 在释放队列锁前发布本次任务的取消标志，覆盖排队、抓图和建窗。
        if let Some(Control::Trigger(_, cancelled)) = queue.pending.back() {
            queue.selection_cancelled = Some(Arc::clone(cancelled));
        }
        Ok(())
    }
    /// 成功仅表示已投递；终止由 TrayStopped 通知，不为合法框选设置时限。
    pub(crate) fn trigger(&self, span: tracing::Span) -> Result<(), ()> {
        self.send(Control::Trigger(
            super::QueuedTaskSpan::new(span, "tray"),
            Arc::new(AtomicBool::new(false)),
        ))
    }

    pub(super) fn mark_selection_cancelled(&self) {
        let slot = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cancelled) = slot
            .as_ref()
            .and_then(|queue| queue.selection_cancelled.as_ref())
        {
            cancelled.store(true, Ordering::Release);
        }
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
    pub(super) fn save_hotkey(
        &self,
        name: String,
        copy: bool,
        persist: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> HotkeyReceipt {
        self.exchange_hotkey(name, copy, persist, |rx| {
            rx.recv_timeout(std::time::Duration::from_secs(2))
        })
    }

    fn exchange_hotkey(
        &self,
        name: String,
        copy: bool,
        persist: impl FnOnce() -> Result<(), String> + Send + 'static,
        receive: impl FnOnce(
            &mpsc::Receiver<Result<(), String>>,
        ) -> Result<Result<(), String>, mpsc::RecvTimeoutError>,
    ) -> HotkeyReceipt {
        let (tx, rx) = mpsc::sync_channel(1);
        let control = Control::Replace {
            name,
            copy,
            persist: Box::new(persist),
            response: tx,
            span: tracing::Span::current(),
        };
        if self.send(control).is_err() {
            let message = if copy {
                "托盘服务已退出或无法投递图片复制热键更新"
            } else {
                "托盘服务已退出或无法投递热键更新"
            };
            return HotkeyReceipt::Done(Err(message.into()));
        }
        match receive(&rx) {
            Ok(result) => HotkeyReceipt::Done(result),
            Err(_) => HotkeyReceipt::Late(rx),
        }
    }
    pub(super) fn registered_hotkeys(&self) -> (bool, bool) {
        self.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref().map_or((false, false), |queue| {
                (queue.registered_ocr_hotkey.is_some(), queue.registered_copy_hotkey.is_some())
            })
    }

    pub(super) fn unavailable() -> Self {
        Self {
            hwnd: 0,
            queue: Arc::new(Mutex::new(None)),
            post_control: |_| false,
        }
    }

    pub(super) fn copy_available(&self, hotkey: &str) -> bool {
        self.matches_registration(hotkey, |queue| queue.registered_copy_hotkey)
    }

    pub(super) fn ocr_available(&self, hotkey: &str) -> bool {
        self.matches_registration(hotkey, |queue| queue.registered_ocr_hotkey)
    }

    /// 设置值与实际注册组合一致时，才确认热键已生效。
    fn matches_registration(
        &self,
        hotkey: &str,
        registered: impl FnOnce(&ControlQueue) -> Option<(u32, u32)>,
    ) -> bool {
        let Ok(keys) = parse_hotkey(hotkey) else {
            return false;
        };
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|queue| registered(queue) == Some(keys))
    }
    #[cfg(test)]
    pub(super) fn is_available(&self) -> bool {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }
    pub(super) fn stop(&self) -> Result<(), String> {
        self.mark_selection_cancelled();
        let _ = Self::cancel_selection();
        self.stop_with(std::time::Duration::from_secs(2))
    }

    fn stop_with(&self, timeout: std::time::Duration) -> Result<(), String> {
        self.stop_after(|rx| rx.recv_timeout(timeout))
    }

    fn stop_after(
        &self,
        receive: impl FnOnce(&mpsc::Receiver<()>) -> Result<(), mpsc::RecvTimeoutError>,
    ) -> Result<(), String> {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.send(Control::Stop(tx)).is_ok() && receive(&rx).is_ok() {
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
            post_control: |_| true,
        }
    }

    /// 死队列替身：send 立即失败（队列已取走），不投递任何消息。
    pub(super) fn dead_for_test() -> Self {
        Self::unavailable()
    }
}

fn post_control(hwnd: usize) -> bool {
    // SAFETY: 仅按值传递托盘窗口句柄与常量。调用方持有队列锁，避免向复用的句柄投递。
    unsafe { PostMessageW(hwnd as HWND, WM_APP_CONTROL, 0, 0) != 0 }
}

pub(super) fn start(
    sender: mpsc::Sender<Command>,
    hotkey: String,
    copy_hotkey: String,
    autostart: bool,
    update_clock: Option<mpsc::Sender<ClockEvent>>,
) -> Result<TrayHandle, String> {
    let config = TrayConfig {
        sender,
        hotkey,
        copy_hotkey,
        autostart,
        update_clock,
    };
    start_with(config, std::time::Duration::from_secs(5), |startup| {
        startup
            .spawn(
                SYSTEM_TRAY,
                &SYSTEM_WINDOW,
                post_control,
                std::thread::sleep,
            )
            .map(drop)
    })
}

type StartupReply = mpsc::SyncSender<Result<TrayHandle, String>>;

struct TrayStartup {
    config: TrayConfig,
    ready: StartupReply,
    span: tracing::Span,
}

impl TrayStartup {
    fn spawn(
        self,
        platform: impl TrayPlatform + Send + 'static,
        windows: &'static WindowApi,
        wake: fn(usize) -> bool,
        wait: fn(std::time::Duration),
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        std::thread::Builder::new()
            .name("snap-ocr-tray".into())
            .spawn(move || self.run(&platform, windows, wake, wait))
    }

    fn run(
        self,
        platform: &impl TrayPlatform,
        windows: &WindowApi,
        wake: fn(usize) -> bool,
        wait: impl Fn(std::time::Duration),
    ) {
        let _entered = self.span.enter();
        run_tray(platform, windows, self.config, self.ready, wake, wait);
    }
}

fn start_with(
    config: TrayConfig,
    within: std::time::Duration,
    launch: impl FnOnce(TrayStartup) -> std::io::Result<()>,
) -> Result<TrayHandle, String> {
    // 只有调用方实际收到回执，启动才成立；缓冲会让超时边缘的回执无人接管。
    let (ready, result) = mpsc::sync_channel(0);
    launch(TrayStartup {
        config,
        ready,
        span: tracing::Span::current(),
    })
    .map_err(|error| format!("无法启动托盘线程：{error}"))?;
    result.recv_timeout(within).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => "托盘初始化超时".to_owned(),
        mpsc::RecvTimeoutError::Disconnected => "托盘线程在初始化完成前退出".to_owned(),
    })?
}

struct WindowApi {
    module: unsafe extern "system" fn(*const u16) -> HMODULE,
    register_class: unsafe extern "system" fn(*const WNDCLASSW) -> u16,
    create: super::clipboard::CreateWindow,
    next: unsafe extern "system" fn(*mut MSG, HWND, u32, u32) -> i32,
    translate: unsafe extern "system" fn(*const MSG) -> i32,
    dispatch: unsafe extern "system" fn(*const MSG) -> LRESULT,
}

const SYSTEM_WINDOW: WindowApi = WindowApi {
    module: GetModuleHandleW,
    register_class: RegisterClassW,
    create: CreateWindowExW,
    next: GetMessageW,
    translate: TranslateMessage,
    dispatch: DispatchMessageW,
};

fn run_tray(
    platform: &impl TrayPlatform,
    windows: &WindowApi,
    config: TrayConfig,
    ready: mpsc::SyncSender<Result<TrayHandle, String>>,
    wake: fn(usize) -> bool,
    wait: impl Fn(std::time::Duration),
) {
    let started = std::time::Instant::now();
    tracing::info!(event = "ocr_tray_started", "开始初始化截图托盘");
    let class_name = wide("JchToolsSnapOcrTray");
    // SAFETY: 模块名传 null 表示取当前进程可执行文件的句柄，不解引用任何指针。
    let instance = unsafe { (windows.module)(null()) };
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
    if unsafe { (windows.register_class)(&raw const wnd) } == 0 {
        tracing::error!(
            event = "ocr_tray_failed",
            stage = "register_class",
            error_type = "win32",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "托盘窗口类型注册失败"
        );
        let _ = ready.send(Err("托盘窗口类型注册失败".into()));
        return;
    }
    // SAFETY: class 与 title 均指向仍存活的 class_name（NUL 结尾宽字符串），
    // 其余句柄为 null 或当前实例句柄，lpParam 为 null。
    let hwnd = unsafe {
        (windows.create)(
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
        let _ = ready.send(Err("托盘消息窗口创建失败".into()));
        return;
    }
    let queue = initialize_tray(platform, hwnd, config, started, || started.elapsed(), wait);
    let initialized = queue.is_ok();
    let delivered = ready
        .send(queue.map(|queue| TrayHandle {
            hwnd: hwnd as usize,
            queue,
            post_control: wake,
        }))
        .is_ok();
    // 初始化超时后无人接管托盘；即使销毁窗口失败，也要主动释放热键和图标。
    if !initialized || !delivered {
        cleanup_tray_state(platform, hwnd, None);
        platform.destroy(hwnd);
        return;
    }
    loop {
        // SAFETY: MSG 为纯数据 C 结构体，全零是有效初始值，字段随后由 GetMessageW 填写。
        let mut msg = unsafe { std::mem::zeroed::<MSG>() };
        // SAFETY: msg 为栈上有效输出缓冲，指针在调用期间有效；hwnd 传 null 表示取本线程全部消息。
        let code = unsafe { (windows.next)(&raw mut msg, null_mut(), 0, 0) };
        if finish_message_loop(platform, hwnd, code) {
            break;
        }
        // SAFETY: msg 已由 GetMessageW 填成有效消息结构，只读指针在调用期间有效。
        unsafe { (windows.translate)(&raw const msg) };
        // SAFETY: msg 为同一有效消息结构，只读指针在调用期间有效。
        unsafe { (windows.dispatch)(&raw const msg) };
    }
    tracing::info!(event = "ocr_tray_stopped", "截图托盘线程已停止");
}

struct TrayConfig {
    sender: mpsc::Sender<Command>,
    hotkey: String,
    copy_hotkey: String,
    autostart: bool,
    update_clock: Option<mpsc::Sender<ClockEvent>>,
}

fn initialize_tray(
    platform: &impl TrayPlatform,
    hwnd: HWND,
    config: TrayConfig,
    started: std::time::Instant,
    elapsed: impl Fn() -> std::time::Duration,
    wait: impl Fn(std::time::Duration),
) -> Result<SharedQueue, String> {
    let TrayConfig {
        sender,
        hotkey,
        copy_hotkey,
        autostart,
        update_clock,
    } = config;
    let (modifiers, key) = parse_hotkey(&hotkey).inspect_err(|_| {
        tracing::error!(
            event = "ocr_tray_failed",
            stage = "parse_hotkey",
            error_type = "invalid_hotkey",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "托盘热键配置无效"
        );
    })?;
    tracing::info!(
        event = "ocr_hotkey_initial_registration_started",
        hotkey,
        modifiers,
        key,
        "开始注册截图识别快捷键"
    );
    let registration = platform.register(hwnd, ID_ACTIVE, modifiers, key);
    if let Err(error) = &registration {
        tracing::warn!(
            event = "ocr_hotkey_unavailable",
            stage = "initial_registration",
            error_type = "registration",
            error_code = error.raw_os_error(),
            hotkey,
            modifiers,
            key,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图识别热键注册失败，后台仍运行"
        );
        let _ = sender.send(Command::HotkeyUnavailable(
            "截图识别快捷键注册失败，请在截图 OCR 页设置其他组合；后台服务仍在运行".into(),
        ));
    }
    let hotkey_registered = registration.is_ok();
    let copy_keys = parse_hotkey(&copy_hotkey)
        .ok()
        .filter(|keys| *keys != (modifiers, key));
    let copy_hotkey_registered = copy_keys
        .is_some_and(|(mods, key)| platform.register(hwnd, ID_COPY_ACTIVE, mods, key).is_ok());
    if !copy_hotkey_registered {
        let _ = sender.send(Command::HotkeyUnavailable(
            "图片复制快捷键冲突或注册失败，请在截图 OCR 页修改；OCR 设置保持不变".into(),
        ));
    }
    let queue = Arc::new(Mutex::new(Some(ControlQueue {
        registered_copy_hotkey: copy_keys.filter(|_| copy_hotkey_registered),
        registered_ocr_hotkey: hotkey_registered.then_some((modifiers, key)),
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
    let mut icon_registered = register_tray_icon(platform, hwnd, &hotkey);
    let interval = std::time::Duration::from_millis(u64::from(ICON_RETRY_INTERVAL_MS));
    for _ in 0..ICON_RETRY_LIMIT {
        if icon_registered || elapsed() + interval >= std::time::Duration::from_secs(5) {
            break;
        }
        // 最多五次，且不越过调用方的五秒初始化预算。
        wait(interval);
        icon_registered = register_tray_icon(platform, hwnd, &hotkey);
    }
    if !icon_registered {
        tracing::error!(
            event = "ocr_tray_failed",
            stage = "notify_icon",
            error_type = "win32",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "托盘图标创建失败，保留消息循环以便接收系统电源事件并在资源管理器重启后恢复"
        );
    }
    super::runtime::publish_tray(icon_registered, false);
    if icon_registered && !autostart && hotkey_registered {
        let _ = notify(
            platform,
            hwnd,
            Some(&format!("已启动，按 {hotkey} 截图")),
            &hotkey,
            NIM_MODIFY,
        );
    }
    tracing::info!(
        event = "ocr_tray_ready",
        hotkey,
        hotkey_registered,
        icon_registered,
        elapsed_ms = crate::logging::elapsed_ms(started),
        "截图托盘消息循环就绪"
    );
    Ok(queue)
}

fn finish_message_loop(platform: &impl TrayPlatform, hwnd: HWND, code: i32) -> bool {
    if !message_loop_requires_cleanup(code) {
        return false;
    }
    let failure = if code < 0 {
        tracing::error!(
            event = "ocr_tray_failed",
            stage = "message_loop",
            error_type = "win32",
            "托盘消息循环失败"
        );
        Some("托盘消息循环失败；快捷键与托盘已清理")
    } else {
        None
    };
    // 正常 WM_DESTROY 已经清理；消息泵先退出时仍须销毁本线程的窗口。
    if cleanup_tray_state(platform, hwnd, failure) {
        platform.destroy(hwnd);
    }
    true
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

#[cfg(test)]
pub(super) mod observed_trace {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Debug)]
    pub(crate) struct Entry {
        #[cfg(feature = "perf-tracing")]
        pub(crate) name: &'static str,
        pub(crate) fields: BTreeMap<&'static str, String>,
    }

    impl Entry {
        pub(crate) fn field(&self, key: &str) -> Option<&str> {
            self.fields.get(key).map(String::as_str)
        }
    }

    impl Visit for Entry {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            let _ = self.fields.insert(field.name(), format!("{value:?}"));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            let _ = self.fields.insert(field.name(), value.into());
        }
    }

    struct Observer {
        events: Arc<Mutex<Vec<Entry>>>,
        next_span_id: AtomicU64,
    }

    impl Subscriber for Observer {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, attrs: &Attributes<'_>) -> Id {
            let mut entry = Entry {
                #[cfg(feature = "perf-tracing")]
                name: attrs.metadata().name(),
                fields: BTreeMap::new(),
            };
            attrs.record(&mut entry);
            self.store(entry);
            Id::from_u64(self.next_span_id.fetch_add(1, Ordering::Relaxed))
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let mut entry = Entry {
                #[cfg(feature = "perf-tracing")]
                name: event.metadata().name(),
                fields: BTreeMap::new(),
            };
            event.record(&mut entry);
            self.store(entry);
        }
    }

    impl Observer {
        fn store(&self, entry: Entry) {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(entry);
        }
    }

    pub(crate) fn observe<T>(run: impl FnOnce() -> T) -> (T, Vec<Entry>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let value = tracing::subscriber::with_default(
            Observer {
                events: events.clone(),
                next_span_id: AtomicU64::new(1),
            },
            run,
        );
        let events = std::mem::take(
            &mut *events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        (value, events)
    }
}

#[cfg(test)]
mod lifecycle_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    thread_local! {
        static PUMP_ATTEMPTED: Cell<bool> = const { Cell::new(false) };
    }

    #[derive(Default)]
    struct Lifecycle {
        icon_visible: Cell<bool>,
        destroyed: Arc<AtomicBool>,
        destroy_denied: bool,
        can_register_icon: Cell<Option<bool>>,
        timer_unavailable: Cell<bool>,
        key_in_use: Cell<Option<u32>>,
        keys: RefCell<std::collections::BTreeMap<i32, (u32, u32)>>,
        capture_unavailable: bool,
        cancel_during_capture: Option<Arc<AtomicBool>>,
        select_unavailable: bool,
        selection: RefCell<capture_win::SelectedImage>,
        notice: RefCell<Option<Result<String, std::string::FromUtf16Error>>>,
    }

    impl TrayPlatform for Lifecycle {
        type Frame = ();

        fn route_to_recorder(&self, _: bool) -> bool {
            false
        }

        fn icon(&self) -> HICON {
            std::ptr::dangling_mut()
        }

        fn notify(&self, message: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
            if message == NIM_ADD {
                if self.can_register_icon.get() == Some(false) {
                    return false;
                }
                self.icon_visible.set(true);
            } else if message == NIM_DELETE {
                self.icon_visible.set(false);
            } else if message == NIM_MODIFY && data.uFlags & NIF_INFO != 0 {
                let body = data.szInfo;
                let end = body
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(body.len());
                let _ = self.notice.replace(Some(String::from_utf16(&body[..end])));
            }
            true
        }

        fn register(
            &self,
            _: HWND,
            id: i32,
            modifiers: u32,
            key: u32,
        ) -> Result<(), std::io::Error> {
            if self.key_in_use.get() == Some(key) {
                return Err(std::io::Error::from_raw_os_error(1409));
            }
            let _ = self.keys.borrow_mut().insert(id, (modifiers, key));
            Ok(())
        }

        fn unregister(&self, _: HWND, id: i32) -> Result<(), std::io::Error> {
            let _ = self.keys.borrow_mut().remove(&id);
            Ok(())
        }

        fn set_retry_timer(&self, _: HWND) -> Result<(), std::io::Error> {
            if self.timer_unavailable.get() {
                return Err(std::io::Error::from_raw_os_error(5));
            }
            Ok(())
        }

        fn kill_retry_timer(&self, _: HWND) {}

        fn capture(&self) -> Result<Self::Frame, String> {
            if let Some(cancelled) = &self.cancel_during_capture {
                cancelled.store(true, Ordering::Release);
            }
            if self.capture_unavailable {
                Err("画面不可用".into())
            } else {
                Ok(())
            }
        }

        fn select(
            &self,
            (): (),
            _: &tracing::Span,
            _: &AtomicBool,
        ) -> Result<capture_win::SelectedImage, String> {
            if self.select_unavailable {
                Err("选区不可用".into())
            } else {
                Ok(self.selection.take())
            }
        }

        fn cancel_selection(&self) {}

        fn destroy(&self, hwnd: HWND) -> bool {
            if self.destroy_denied {
                return false;
            }
            self.destroyed.store(true, Ordering::Relaxed);
            let _ = dispatch(self, 0, hwnd, WM_DESTROY, 0, 0);
            true
        }

        fn quit(&self) {}

        fn menu(&self, _: HWND) -> i32 { 0 }
    }

    unsafe extern "system" fn register_message(_: *const u16) -> u32 {
        0
    }

    unsafe extern "system" fn default_window(_: HWND, _: u32, _: WPARAM, _: LPARAM) -> LRESULT {
        37
    }

    unsafe extern "system" fn module(_: *const u16) -> HMODULE {
        std::ptr::dangling_mut()
    }

    unsafe extern "system" fn register_class(_: *const WNDCLASSW) -> u16 {
        1
    }

    unsafe extern "system" fn create(
        _: u32,
        _: *const u16,
        _: *const u16,
        _: u32,
        _: i32,
        _: i32,
        _: i32,
        _: i32,
        _: HWND,
        _: HMENU,
        _: windows_sys::Win32::Foundation::HINSTANCE,
        _: *const std::ffi::c_void,
    ) -> HWND {
        std::ptr::dangling_mut()
    }

    unsafe extern "system" fn next(_: *mut MSG, _: HWND, _: u32, _: u32) -> i32 {
        PUMP_ATTEMPTED.with(|attempted| attempted.set(true));
        0
    }

    unsafe extern "system" fn translate(_: *const MSG) -> i32 {
        0
    }

    unsafe extern "system" fn dispatch_message(_: *const MSG) -> LRESULT {
        0
    }

    const WINDOW: WindowApi = WindowApi {
        module,
        register_class,
        create,
        next,
        translate,
        dispatch: dispatch_message,
    };

    fn config(sender: mpsc::Sender<Command>) -> TrayConfig {
        TrayConfig {
            sender,
            hotkey: "Ctrl+Alt+O".into(),
            copy_hotkey: "Ctrl+Alt+C".into(),
            autostart: true,
            update_clock: None,
        }
    }

    #[test]
    fn expired_startup_releases_the_icon_and_hotkeys_even_if_window_destruction_fails() {
        let (sender, commands) = mpsc::channel();
        let appliance = Lifecycle {
            destroy_denied: true,
            ..Lifecycle::default()
        };
        let delayed = Cell::new(None);
        let result = start_with(config(sender), Duration::ZERO, |startup| {
            delayed.set(Some(startup));
            Ok(())
        });
        assert_eq!(result.err().as_deref(), Some("托盘初始化超时"));
        delayed
            .take()
            .unwrap()
            .run(&appliance, &WINDOW, |_| true, |_| {});
        assert!(!appliance.icon_visible.get());
        assert!(appliance.keys.borrow().is_empty());
        assert!(matches!(commands.try_recv(), Ok(Command::TrayStopped)));
        assert!(
            !PUMP_ATTEMPTED.with(Cell::get),
            "不能在没有托盘所有者时进入消息循环"
        );
    }

    #[test]
    fn startup_distinguishes_launch_failure_and_early_worker_exit_from_timeout() {
        let (sender, _) = mpsc::channel();
        let launch_failure = start_with(config(sender.clone()), Duration::ZERO, |_| {
            Err(std::io::Error::other("资源不足"))
        });
        assert_eq!(
            launch_failure.err().as_deref(),
            Some("无法启动托盘线程：资源不足")
        );
        let early_exit = start_with(config(sender), Duration::ZERO, |_| Ok(()));
        assert_eq!(
            early_exit.err().as_deref(),
            Some("托盘线程在初始化完成前退出")
        );
    }

    #[test]
    fn background_tray_publishes_a_handle_then_destroys_the_window_on_pump_failure() {
        unsafe extern "system" fn fail_message(_: *mut MSG, _: HWND, _: u32, _: u32) -> i32 {
            -1
        }

        const FAILED_PUMP: WindowApi = WindowApi {
            next: fail_message,
            ..WINDOW
        };

        let (sender, commands) = mpsc::channel();
        let appliance = Lifecycle::default();
        let destroyed = appliance.destroyed.clone();
        let worker = Cell::new(None);
        let tray = start_with(config(sender), Duration::from_secs(5), |startup| {
            worker.set(Some(startup.spawn(
                appliance,
                &FAILED_PUMP,
                |_| true,
                |_| {},
            )?));
            Ok(())
        })
        .unwrap();
        worker.take().unwrap().join().unwrap();

        assert!(matches!(commands.try_recv(), Ok(Command::TrayStopped)));
        assert!(
            matches!(commands.try_recv(), Ok(Command::HotkeyUnavailable(reason)) if reason.contains("消息循环失败"))
        );
        assert!(!tray.is_available());
        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[test]
    fn startup_returns_invalid_hotkey_instead_of_timeout_and_exits() {
        let (sender, commands) = mpsc::channel();
        let appliance = Lifecycle::default();
        let mut invalid = config(sender);
        invalid.hotkey = "no-key".into();
        let (ready, result) = mpsc::sync_channel(1);
        let (_, trace) = observed_trace::observe(|| {
            TrayStartup {
                config: invalid,
                ready,
                span: tracing::Span::none(),
            }
            .run(&appliance, &WINDOW, |_| true, |_| {});
        });
        let result = result.try_recv().unwrap();
        assert_eq!(result.err().as_deref(), Some("快捷键主键不支持"));
        assert!(appliance.destroyed.load(Ordering::Relaxed));
        assert!(commands.try_recv().is_err());
        assert!(trace.iter().any(|entry| {
            entry.field("event") == Some("ocr_tray_failed")
                && entry.field("stage") == Some("parse_hotkey")
                && entry.field("elapsed_ms").is_some()
        }));
    }

    #[test]
    fn replacing_active_hotkey_with_an_alias_does_not_require_a_free_second_registration() {
        let host = Lifecycle::default();
        let (sender, commands) = mpsc::channel();
        initialize_tray(
            &host,
            null_mut(),
            config(sender),
            std::time::Instant::now(),
            || Duration::ZERO,
            |_| {},
        )
        .unwrap();
        let (send, receipt) = mpsc::sync_channel(1);
        // Windows 不允许将相同组合再次注册到备用 ID。
        host.key_in_use.set(Some(u32::from(b'O')));
        replace_hotkey(&host, null_mut(), " Control + ALT + o ", &send, false, || Ok(()));
        assert_eq!(receipt.try_recv(), Ok(Ok(())));
        let _ = dispatch(&host, 0, null_mut(), WM_HOTKEY, ID_ACTIVE as usize, 0);
        assert!(matches!(commands.try_recv(), Ok(Command::CaptureRequested)));

        host.key_in_use.set(Some(u32::from(b'C')));
        replace_hotkey(&host, null_mut(), "control+ALT+c", &send, true, || Ok(()));
        assert_eq!(receipt.try_recv(), Ok(Ok(())));
        let _ = dispatch(&host, 0, null_mut(), WM_HOTKEY, ID_COPY_ACTIVE as usize, 0);
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::CopyCaptureRequested)
        ));
    }

    #[test]
    fn startup_icon_failure_keeps_hotkeys_and_clock_working_until_explorer_recovers() {
        let (sender, commands) = mpsc::channel();
        let (send_clock, clock) = mpsc::channel();
        let mut config = config(sender);
        config.update_clock = Some(send_clock);
        let host = Lifecycle {
            can_register_icon: Cell::new(Some(false)),
            ..Lifecycle::default()
        };
        let hwnd = std::ptr::dangling_mut();
        let (result, trace) = observed_trace::observe(|| {
            initialize_tray(
                &host,
                hwnd,
                config,
                std::time::Instant::now(),
                || Duration::ZERO,
                |_| {},
            )
        });
        let tray = TrayHandle {
            hwnd: hwnd as usize,
            queue: result.unwrap(),
            post_control: |_| true,
        };
        assert!(!host.icon_visible.get());
        assert!(trace
            .iter()
            .any(|entry| entry.field("event") == Some("ocr_tray_failed")
                && entry.field("stage") == Some("notify_icon")
                && entry.field("error_type") == Some("win32")));

        let taskbar_created = WM_APP + 40;
        let _ = dispatch(&host, taskbar_created, hwnd, WM_HOTKEY, ID_ACTIVE as usize, 0);
        assert!(matches!(commands.try_recv(), Ok(Command::CaptureRequested)));
        let _ = dispatch(&host, taskbar_created, hwnd, WM_HOTKEY, ID_COPY_ACTIVE as usize, 0);
        assert!(matches!(commands.try_recv(), Ok(Command::CopyCaptureRequested)));
        let _ = dispatch(&host, taskbar_created, hwnd, WM_TIMECHANGE, 0, 0);
        assert!(matches!(clock.try_recv(), Ok(ClockEvent::Changed(_))));

        host.can_register_icon.set(Some(true));
        let _ = dispatch(&host, taskbar_created, hwnd, taskbar_created, 0, 0);
        assert!(host.icon_visible.get());
        assert!(finish_message_loop(&host, hwnd, 0));
        assert!(host.destroyed.load(Ordering::Relaxed));
        assert!(host.keys.borrow().is_empty());
        assert!(!host.icon_visible.get());
        assert!(!tray.is_available());
        assert!(matches!(commands.try_recv(), Ok(Command::TrayStopped)));
    }

    #[test]
    fn explorer_recovery_distinguishes_timer_denial_from_retries_exhausted() {
        let host = Lifecycle::default();
        let (sender, commands) = mpsc::channel();
        initialize_tray(
            &host,
            null_mut(),
            config(sender),
            std::time::Instant::now(),
            || Duration::ZERO,
            |_| {},
        )
        .unwrap();
        let created = WM_APP + 40;
        host.icon_visible.set(false);
        host.can_register_icon.set(Some(false));
        host.timer_unavailable.set(true);
        let (_, initial) = observed_trace::observe(|| {
            let _ = dispatch(&host, created, null_mut(), created, 0, 0);
            let _ = dispatch(&host, created, null_mut(), WM_TIMER, ID_ICON_RETRY, 0);
        });
        let timer = initial
            .iter()
            .find(|entry| entry.field("event") == Some("ocr_tray_icon_retry_failed"))
            .unwrap();
        assert!(timer.field("error").is_some());
        assert!(!initial
            .iter()
            .any(|entry| entry.field("event") == Some("ocr_tray_icon_retry_exhausted")));

        host.timer_unavailable.set(false);
        let (_, retries) = observed_trace::observe(|| {
            let _ = dispatch(&host, created, null_mut(), created, 0, 0);
            for _ in 0..ICON_RETRY_LIMIT + 1 {
                let _ = dispatch(&host, created, null_mut(), WM_TIMER, ID_ICON_RETRY, 0);
            }
        });
        let exhausted: Vec<_> = retries
            .iter()
            .filter(|entry| entry.field("event") == Some("ocr_tray_icon_retry_exhausted"))
            .collect();
        assert_eq!(exhausted.len(), 1);
        assert_eq!(
            exhausted[0].field("retries"),
            Some(ICON_RETRY_LIMIT.to_string().as_str())
        );
        assert!(!host.icon_visible.get());
        let _ = dispatch(&host, created, null_mut(), WM_HOTKEY, ID_ACTIVE as usize, 0);
        assert!(
            matches!(commands.try_recv(), Ok(Command::CaptureRequested)),
            "图标故障不能移除热键"
        );
    }

    #[test]
    fn conflicting_hotkey_reports_failure_instead_of_claiming_replacement() {
        let host = Lifecycle::default();
        let (sender, commands) = mpsc::channel();
        initialize_tray(
            &host,
            null_mut(),
            config(sender),
            std::time::Instant::now(),
            || Duration::ZERO,
            |_| {},
        )
        .unwrap();
        let (send, receipt) = mpsc::sync_channel(1);
        host.key_in_use.set(Some(u32::from(b'P')));
        let (_, failure) = observed_trace::observe(|| {
            replace_hotkey(&host, null_mut(), "Ctrl+Alt+P", &send, false, || Ok(()));
        });
        assert!(receipt
            .try_recv()
            .unwrap()
            .unwrap_err()
            .contains("原快捷键保持有效"));
        assert!(failure.iter().any(|entry| entry.field("event")
            == Some("ocr_hotkey_replace_failed")
            && entry.field("hotkey") == Some("Ctrl+Alt+P")
            && entry.field("error_type") == Some("registration")));
        assert!(!failure
            .iter()
            .any(|entry| entry.field("event") == Some("ocr_hotkey_replace_completed")));

        host.key_in_use.set(None);
        let (_, success) = observed_trace::observe(|| {
            replace_hotkey(&host, null_mut(), "Ctrl+Alt+P", &send, false, || Ok(()));
        });
        assert_eq!(receipt.try_recv(), Ok(Ok(())));
        assert!(success.iter().any(|entry| entry.field("event")
            == Some("ocr_hotkey_replace_completed")
            && entry.field("hotkey") == Some("Ctrl+Alt+P")));
        let _ = dispatch(&host, 0, null_mut(), WM_HOTKEY, ID_ACTIVE as usize, 0);
        assert!(commands.try_recv().is_err());
        let _ = dispatch(&host, 0, null_mut(), WM_HOTKEY, ID_STANDBY as usize, 0);
        assert!(matches!(commands.try_recv(), Ok(Command::CaptureRequested)));
    }

    #[test]
    fn tray_notification_keeps_valid_unicode_when_a_surrogate_pair_crosses_the_limit() {
        let host = Lifecycle::default();
        let (sender, _) = mpsc::channel();
        let queue = initialize_tray(
            &host,
            null_mut(),
            config(sender),
            std::time::Instant::now(),
            || Duration::ZERO,
            |_| {},
        )
        .unwrap();
        let handle = TrayHandle {
            hwnd: 0,
            queue,
            post_control: |_| true,
        };

        for ascii_length in [253, 254] {
            let prefix = "a".repeat(ascii_length);
            handle.notice(format!("{prefix}😀后面的文字"));
            let _ = dispatch(&host, 0, null_mut(), WM_APP_CONTROL, 0, 0);
            let actual = host.notice.take().unwrap().unwrap();
            let expected = if ascii_length == 253 {
                prefix + "😀"
            } else {
                prefix
            };
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn failed_explorer_message_registration_does_not_mistake_wm_null_for_restart() {
        let (sender, commands) = mpsc::channel();
        let host = Lifecycle::default();
        let handle = initialize_tray(
            &host,
            null_mut(),
            config(sender),
            std::time::Instant::now(),
            || Duration::ZERO,
            |_| {},
        )
        .unwrap();
        let registered = register_taskbar_created(register_message);
        host.icon_visible.set(false);

        // SAFETY: default_window 是无副作用的替身，测试不访问真实窗口。
        let fallback = unsafe {
            route_window_message(&host, registered, default_window, null_mut(), WM_NULL, 0, 0)
        };
        assert_eq!(fallback, 37);
        assert!(
            !host.icon_visible.get(),
            "WM_NULL 不能触发重新注册通知区图标"
        );
        // SAFETY: 同上；关闭命令只销毁内存中的托盘实例。
        let handled = unsafe {
            route_window_message(
                &host,
                registered,
                default_window,
                null_mut(),
                WM_CLOSE,
                0,
                0,
            )
        };
        assert_eq!(handled, 0);
        assert!(handle.lock().unwrap().is_none());
        assert!(matches!(commands.try_recv(), Ok(Command::TrayStopped)));
    }

    #[test]
    fn cancellation_during_capture_skips_selection_and_finishes_once() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let platform = Lifecycle {
            cancel_during_capture: Some(Arc::clone(&cancelled)),
            select_unavailable: true,
            ..Lifecycle::default()
        };
        let (commands, replies) = mpsc::channel();
        capture_selected(&platform, &commands, &tracing::Span::none(), &cancelled);
        assert!(matches!(
            replies.try_recv(),
            Ok(Command::CancelledSelection)
        ));
        assert!(replies.try_recv().is_err());
    }
    #[test]
    fn operator_diagnostics_distinguish_screen_and_selection_failures_without_logging_pixels() {
        let (commands, replies) = mpsc::channel();
        for (platform, stage, reason) in [
            (
                Lifecycle {
                    capture_unavailable: true,
                    ..Lifecycle::default()
                },
                "capture",
                "画面不可用",
            ),
            (
                Lifecycle {
                    select_unavailable: true,
                    ..Lifecycle::default()
                },
                "selection",
                "选区不可用",
            ),
        ] {
            let (_, trace) = observed_trace::observe(|| {
                capture_selected(&platform, &commands, &tracing::Span::none(), &AtomicBool::new(false))
            });
            assert!(
                matches!(replies.try_recv(), Ok(Command::CaptureFailed(cause)) if cause == reason)
            );
            let failure = trace
                .iter()
                .find(|entry| entry.field("event") == Some("ocr_capture_failed"))
                .unwrap();
            assert_eq!(failure.field("stage"), Some(stage));
            assert_eq!(failure.field("reason"), Some(reason));
            assert_eq!(
                trace
                    .iter()
                    .any(|entry| entry.field("event") == Some("ocr_screen_capture_completed")),
                stage == "selection"
            );
        }

        let image = capture_win::BgrImage::from_vec(1, 2, vec![77, 71, 38, 94, 3, 7]).unwrap();
        let bounds = (-3, 4, 5, 6);
        let platform = Lifecycle {
            selection: RefCell::new(Some((image.clone(), bounds))),
            ..Lifecycle::default()
        };
        let (_, trace) = observed_trace::observe(|| {
            capture_selected(&platform, &commands, &tracing::Span::none(), &AtomicBool::new(false))
        });
        assert!(
            matches!(replies.try_recv(), Ok(Command::Image(got, work)) if got == image && work == bounds)
        );
        let selected = trace
            .iter()
            .find(|entry| entry.field("event") == Some("ocr_capture_completed"))
            .unwrap();
        assert_eq!(selected.field("width"), Some("1"));
        assert_eq!(selected.field("height"), Some("2"));
        assert!(trace.iter().all(|entry| entry
            .fields
            .values()
            .all(|field| !field.contains("77, 71, 38, 94"))));
    }
}
