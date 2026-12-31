//! 托盘业务回归：在内存中运行消息处理、热键事务、通知恢复和退出清理。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

// 覆盖 O-14：可设置原版命名键与功能键；重复修饰键/无修饰键不得注册。
#[test]
fn accepts_original_key_domain_but_rejects_invalid_combinations() {
    assert_eq!(parse_hotkey("Ctrl+Alt+O"), Ok((0x4003, 0x4f)));
    assert_eq!(parse_hotkey("Ctrl+Shift+PageDown"), Ok((0x4006, 0x22)));
    assert_eq!(parse_hotkey("Win+F24"), Ok((0x4008, 0x87)));
    for invalid in ["O", "Ctrl+F25", "Ctrl+Ctrl+O", "Alt+O+P", "Ctrl+"] {
        assert!(parse_hotkey(invalid).is_err(), "{invalid} 不应替换有效热键");
    }
}

#[test]
fn parse_hotkey_normalizes_case_spacing_and_aliases() {
    assert_eq!(parse_hotkey("ctrl+alt+o"), parse_hotkey("Ctrl+Alt+O"));
    assert_eq!(parse_hotkey("Ctrl + Alt + O"), parse_hotkey("Ctrl+Alt+O"));
    assert_eq!(parse_hotkey("CONTROL+META+F1"), parse_hotkey("Ctrl+Win+F1"));
    assert_eq!(parse_hotkey("Ctrl+1"), Ok((0x4002, 0x31)));
    assert_eq!(parse_hotkey("Shift+F12"), Ok((0x4004, 0x7b)));
}

#[test]
fn parse_hotkey_accepts_named_keys_and_rejects_gaps() {
    for raw in [
        "Ctrl+Backspace",
        "Ctrl+Tab",
        "Ctrl+Return",
        "Ctrl+Escape",
        "Ctrl+Space",
        "Ctrl+PageUp",
        "Ctrl+End",
        "Ctrl+Home",
        "Ctrl+Left",
        "Ctrl+Up",
        "Ctrl+Right",
        "Ctrl+Down",
        "Ctrl+Insert",
        "Ctrl+Delete",
        "Win+F1",
        "Alt+F4",
    ] {
        assert!(parse_hotkey(raw).is_ok(), "{raw} 应在键域内");
    }
    for invalid in [
        "",
        "Ctrl+Alt",
        "Ctrl+Control+O",
        "Shift+Shift+A",
        "Ctrl+F0",
        "Ctrl+UnknownKey",
        "Ctrl+O+P",
        "Ctrl++O",
    ] {
        assert!(parse_hotkey(invalid).is_err(), "{invalid:?} 不应在键域内");
    }
}

// 覆盖 O-11/O-14/O-16 回归：消息循环异常退出也必须进入托盘清理路径。
#[test]
fn failed_message_loop_requires_tray_cleanup() {
    assert!(message_loop_requires_cleanup(-1));
    assert!(message_loop_requires_cleanup(0));
    assert!(!message_loop_requires_cleanup(1));
}

#[test]
fn fill_writes_utf16_units_and_respects_capacity() {
    let mut tip = [9_u16; 4];
    fill(&mut tip, "ab");
    assert_eq!(tip, [97, 98, 9, 9]);
    let mut title = [0_u16; 3];
    fill(&mut title, "秒启工具箱");
    assert_eq!(title, [0x79d2, 0x542f, 0]);
    let mut empty = [7_u16; 2];
    fill(&mut empty, "");
    assert_eq!(empty, [7, 7]);
}

#[test]
fn icon_retry_counts_down_only_until_registered_or_exhausted() {
    assert_eq!(next_icon_retries_left(5, false), 4);
    assert_eq!(next_icon_retries_left(1, false), 0);
    assert_eq!(next_icon_retries_left(5, true), 0);
    assert_eq!(next_icon_retries_left(0, false), 0);
    assert_eq!(next_icon_retries_left(0, true), 0);
}

#[test]
fn dead_tray_handle_queue_none_is_terminal() {
    // 死队列：所有投递立即确定失败，不等待回执、不投递消息。
    let handle = TrayHandle::dead_for_test();
    assert!(!handle.is_available());
    assert!(handle.trigger(tracing::Span::none()).is_err());
    assert!(matches!(
        handle.save_hotkey("Ctrl+Alt+O".into(), false, || Ok(())),
        super::HotkeyReceipt::Done(Err(message)) if message.contains("托盘服务已退出")
    ));
    assert!(matches!(
        handle.save_hotkey("Ctrl+Alt+C".into(), true, || Ok(())),
        super::HotkeyReceipt::Done(Err(message)) if message.contains("图片复制热键更新")
    ));
    handle.notice("提示");
    assert!(matches!(
        handle.exchange_hotkey("Ctrl+Alt+O".into(), false, || Ok(()), |_| unreachable!()),
        HotkeyReceipt::Done(Err(_))
    ));
    assert!(handle.stop_with(Duration::ZERO).is_ok());
    assert!(!handle.copy_available("Ctrl+Alt+C"));
}

const EXPLORER_RESTART: u32 = WM_APP + 0xabc;
const OCR: &str = "Ctrl+Alt+O";
const COPY: &str = "Ctrl+Alt+C";

#[derive(Default)]
struct InMemoryTray {
    recording: Cell<bool>,
    recorded_copy: Cell<Option<bool>>,
    keys: RefCell<BTreeMap<i32, (u32, u32)>>,
    reject_register: Cell<Option<i32>>,
    reject_unregister: Cell<Option<i32>>,
    missing_icon: Cell<bool>,
    explorer_busy: Cell<u8>,
    icon_add_attempts: Cell<usize>,
    visible: Cell<bool>,
    timer_failure: Cell<bool>,
    retry_timer: Cell<bool>,
    notices: RefCell<Vec<(String, String)>>,
    capture_error: Cell<Option<&'static str>>,
    selection: RefCell<capture_win::SelectedImage>,
    selection_error: Cell<Option<&'static str>>,
    destroying_fails: Cell<bool>,
    cancelled_selection: Cell<bool>,
    quit: Cell<bool>,
    menus: Cell<usize>,
}

impl InMemoryTray {
    fn dispatch(&self, msg: u32, w: WPARAM, l: LPARAM) {
        let _ = self.route(msg, w, l);
    }

    fn route(&self, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        dispatch(self, EXPLORER_RESTART, null_mut(), msg, w, l)
    }

    fn initialize(
        &self,
        config: TrayConfig,
        elapsed: impl Fn() -> Duration,
        wait: impl Fn(Duration),
    ) -> Result<TrayHandle, String> {
        initialize_tray(self, null_mut(), config, Instant::now(), elapsed, wait).map(|queue| {
            TrayHandle {
                hwnd: 0,
                queue,
                post_control: |_| true,
            }
        })
    }

    fn setup(&self) -> (TrayHandle, mpsc::Receiver<Command>) {
        let (config, commands) = config(OCR, COPY, true);
        let handle = self
            .initialize(config, || Duration::ZERO, |_| panic!("图标应立即就绪"))
            .unwrap();
        (handle, commands)
    }
}

fn config(
    hotkey: &str,
    copy_hotkey: &str,
    autostart: bool,
) -> (TrayConfig, mpsc::Receiver<Command>) {
    let (sender, commands) = mpsc::channel();
    (
        TrayConfig {
            sender,
            hotkey: hotkey.into(),
            copy_hotkey: copy_hotkey.into(),
            autostart,
            update_clock: None,
        },
        commands,
    )
}

thread_local! {
    static NATIVE_TRAY: InMemoryTray = InMemoryTray::default();
    static START_STAGE: Cell<StartStage> = const { Cell::new(StartStage::Run) };
    static PUMP_QUIT: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum StartStage {
    RejectClass,
    RejectWindow,
    Run,
}

unsafe extern "system" fn module_handle(_: *const u16) -> HMODULE {
    std::ptr::dangling_mut()
}

unsafe extern "system" fn register_class(_: *const WNDCLASSW) -> u16 {
    START_STAGE.with(|stage| u16::from(stage.get() != StartStage::RejectClass))
}

unsafe extern "system" fn create_window(
    _: u32,
    _: *const u16,
    _: *const u16,
    _: u32,
    _: i32,
    _: i32,
    _: i32,
    _: i32,
    _: HWND,
    _: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    _: windows_sys::Win32::Foundation::HINSTANCE,
    _: *const std::ffi::c_void,
) -> HWND {
    START_STAGE.with(|stage| {
        if stage.get() == StartStage::RejectWindow {
            null_mut()
        } else {
            std::ptr::dangling_mut()
        }
    })
}

unsafe extern "system" fn next_message(message: *mut MSG, _: HWND, _: u32, _: u32) -> i32 {
    if PUMP_QUIT.with(|quit| quit.replace(true)) {
        return 0;
    }
    // SAFETY: run_tray 传入由调用者独占的消息缓冲。
    unsafe {
        message.write(MSG {
            message: WM_APP_TRAY,
            wParam: 1,
            lParam: WM_RBUTTONUP as LPARAM,
            ..MSG::default()
        })
    };
    1
}

unsafe extern "system" fn translate_message(_: *const MSG) -> i32 {
    1
}

unsafe extern "system" fn dispatch_message(message: *const MSG) -> LRESULT {
    // SAFETY: run_tray 在消息分发期间持有该消息。
    let message = unsafe { &*message };
    NATIVE_TRAY.with(|platform| {
        dispatch(
            platform,
            EXPLORER_RESTART,
            message.hwnd,
            message.message,
            message.wParam,
            message.lParam,
        )
        .unwrap_or_default()
    })
}

const WINDOW: WindowApi = WindowApi {
    module: module_handle,
    register_class,
    create: create_window,
    next: next_message,
    translate: translate_message,
    dispatch: dispatch_message,
};

unsafe extern "system" fn shell_icon(
    action: NOTIFY_ICON_MESSAGE,
    data: *const NOTIFYICONDATAW,
) -> i32 {
    // SAFETY: 调用者在本次通知期间持有初始化完毕的参数。
    let data = unsafe { &*data };
    NATIVE_TRAY.with(|platform| i32::from(platform.notify(action, data)))
}

unsafe extern "system" fn register_key(hwnd: HWND, id: i32, mods: u32, key: u32) -> i32 {
    NATIVE_TRAY.with(|platform| i32::from(platform.register(hwnd, id, mods, key).is_ok()))
}

unsafe extern "system" fn unregister_key(hwnd: HWND, id: i32) -> i32 {
    NATIVE_TRAY.with(|platform| i32::from(platform.unregister(hwnd, id).is_ok()))
}

unsafe extern "system" fn start_timer(hwnd: HWND, id: usize, _: u32, _: TIMERPROC) -> usize {
    NATIVE_TRAY.with(|platform| {
        if platform.set_retry_timer(hwnd).is_ok() {
            id
        } else {
            0
        }
    })
}

unsafe extern "system" fn cancel_timer(hwnd: HWND, _: usize) -> i32 {
    NATIVE_TRAY.with(|platform| platform.kill_retry_timer(hwnd));
    1
}

const WIN32_TRAY: WindowsTray = WindowsTray {
    recorder: |copy| NATIVE_TRAY.with(|platform| platform.route_to_recorder(copy)),
    icon: || NATIVE_TRAY.with(InMemoryTray::icon),
    shell: shell_icon,
    register: register_key,
    unregister: unregister_key,
    set_timer: start_timer,
    kill_timer: cancel_timer,
};

#[test]
fn win32_reports_hotkey_conflict_and_recovers_after_explorer_restart() {
    let (config, commands) = config(OCR, COPY, true);
    let (hwnd, now) = (null_mut(), Instant::now());
    let queue = initialize_tray(&WIN32_TRAY, hwnd, config, now, || Duration::ZERO, |_| {}).unwrap();
    let (answer, receipt) = mpsc::sync_channel(1);
    NATIVE_TRAY.with(|platform| {
        platform.reject_register.set(Some(ID_STANDBY));
        replace_hotkey(&WIN32_TRAY, hwnd, "Ctrl+Alt+N", &answer, false, || {
            panic!("注册失败不得写设置")
        });
        assert!(receipt
            .try_recv()
            .unwrap()
            .unwrap_err()
            .contains("原快捷键保持有效"));
        let _ = dispatch(
            &WIN32_TRAY,
            EXPLORER_RESTART,
            hwnd,
            WM_HOTKEY,
            ID_ACTIVE as usize,
            0,
        );
        assert!(matches!(commands.try_recv(), Ok(Command::CaptureRequested)));

        platform.visible.set(false);
        platform.explorer_busy.set(1);
        let _ = dispatch(&WIN32_TRAY, EXPLORER_RESTART, hwnd, EXPLORER_RESTART, 0, 0);
        assert!(platform.retry_timer.get());
        let _ = dispatch(
            &WIN32_TRAY,
            EXPLORER_RESTART,
            hwnd,
            WM_TIMER,
            ID_ICON_RETRY,
            0,
        );
        assert!(platform.visible.get());
        assert!(!platform.retry_timer.get());

        cleanup_tray_state(&WIN32_TRAY, hwnd, None);
        assert!(platform.keys.borrow().is_empty());
        assert!(!platform.visible.get());
        assert!(queue.lock().unwrap().is_none());
    });
}

fn run_fake_tray(hotkey: &str) -> (Result<TrayHandle, String>, mpsc::Receiver<Command>) {
    let (config, commands) = config(hotkey, COPY, true);
    let (ready, result) = mpsc::sync_channel(1);
    NATIVE_TRAY.with(|platform| run_tray(platform, &WINDOW, config, ready, |_| true, |_| {}));
    (result.try_recv().unwrap(), commands)
}

#[test]
fn tray_start_reports_native_setup_failure_without_leaving_hotkeys_or_icon() {
    for (stage, error) in [
        (StartStage::RejectClass, "托盘窗口类型注册失败"),
        (StartStage::RejectWindow, "托盘消息窗口创建失败"),
        (StartStage::Run, "快捷键主键不支持"),
    ] {
        START_STAGE.with(|slot| slot.set(stage));
        let (ready, commands) = run_fake_tray("not-a-key");
        assert_eq!(ready.err().as_deref(), Some(error));
        assert!(commands.try_recv().is_err(), "未就绪的托盘不接受指令");
        NATIVE_TRAY.with(|tray| {
            assert!(!tray.visible.get());
            assert!(tray.keys.borrow().is_empty());
        });
    }
}

#[test]
fn pump_dispatches_ui_commands_before_quit_and_invalidates_published_handle() {
    SHELL_MENU.with(|shell| shell.selection.set(2));
    let (ready, commands) = run_fake_tray(OCR);
    let tray = ready.unwrap();
    assert!(matches!(commands.try_recv(), Ok(Command::OpenSettings)));
    assert!(matches!(commands.try_recv(), Ok(Command::TrayStopped)));
    assert!(commands.try_recv().is_err(), "正常退出不应报告热键异常");
    assert!(
        tray.trigger(tracing::Span::none()).is_err(),
        "退出后不能接收截图"
    );
    NATIVE_TRAY.with(|platform| {
        assert!(!platform.visible.get());
        assert!(platform.keys.borrow().is_empty());
    });
}

#[derive(Default)]
struct ShellMenu {
    selection: Cell<i32>,
    fail_create: Cell<bool>,
    autostart: Cell<bool>,
    waiting_for_foreground_restore: Cell<bool>,
    active: Cell<bool>,
    previous_items: RefCell<Vec<(usize, bool)>>,
    shows: RefCell<Vec<Vec<(usize, bool)>>>,
}

thread_local! { static SHELL_MENU: ShellMenu = ShellMenu::default(); }

unsafe extern "system" fn open_menu() -> HMENU {
    SHELL_MENU.with(|shell| {
        if shell.fail_create.get() || shell.active.replace(true) {
            return null_mut();
        }
        std::ptr::dangling_mut()
    })
}

unsafe extern "system" fn append_menu(_: HMENU, flags: u32, id: usize, _: *const u16) -> i32 {
    SHELL_MENU.with(|shell| {
        shell
            .previous_items
            .borrow_mut()
            .push((id, flags & MF_CHECKED != 0))
    });
    1
}

unsafe extern "system" fn cursor_position(point: *mut POINT) -> i32 {
    // SAFETY: show_menu 提供本次调用有效的 POINT 缓冲。
    unsafe { point.write(POINT { x: -102, y: 56 }) };
    1
}

unsafe extern "system" fn menu_foreground(_: HWND) -> i32 {
    1
}

unsafe extern "system" fn show_native_menu(
    _: HMENU,
    flags: u32,
    x: i32,
    y: i32,
    _: i32,
    _: HWND,
    _: *const windows_sys::Win32::Foundation::RECT,
) -> i32 {
    SHELL_MENU.with(|shell| {
        // 延续 Win32 任务切换约束：若前一次未恢复，下次菜单立即消失。
        if (x, y) != (-102, 56) || shell.waiting_for_foreground_restore.replace(true) {
            return 0;
        }
        shell.shows.borrow_mut().push(shell.previous_items.take());
        // 原生菜单只有在返回命令模式下才直接返回所选项；取消返回零。
        let selection = shell.selection.take();
        if flags & TPM_RETURNCMD != 0 { selection } else { i32::from(selection != 0) }
    })
}

unsafe extern "system" fn post_after_menu(_: HWND, message: u32, _: WPARAM, _: LPARAM) -> i32 {
    if message != WM_NULL {
        return 0;
    }
    SHELL_MENU.with(|shell| shell.waiting_for_foreground_restore.set(false));
    1
}

unsafe extern "system" fn close_menu(_: HMENU) -> i32 {
    SHELL_MENU.with(|shell| i32::from(shell.active.replace(false)))
}

const MENU: MenuApi = MenuApi {
    create: open_menu,
    append: append_menu,
    cursor: cursor_position,
    foreground: menu_foreground,
    track: show_native_menu,
    post: post_after_menu,
    destroy: close_menu,
    autostart: || SHELL_MENU.with(|shell| shell.autostart.get()),
};

#[test]
fn menu_can_reopen_and_reflects_current_startup_state_in_each_popup() {
    SHELL_MENU.with(|shell| {
        shell.fail_create.set(true);
        show_menu(null_mut(), &MENU);
        assert!(shell.shows.borrow().is_empty());
        shell.fail_create.set(false);

        show_menu(null_mut(), &MENU);
        shell.autostart.set(true);
        show_menu(null_mut(), &MENU);
        let shows = shell.shows.borrow();
        assert_eq!(shows.len(), 2, "再次打开的菜单不能立即消失");
        assert!(shows[0].iter().all(|(_, checked)| !checked));
        assert!(shows[1]
            .iter()
            .filter(|(_, checked)| *checked)
            .eq([(3, true)].iter()));
        assert!(!shell.active.get(), "菜单关闭后应释放资源");
    });
}

fn utf16(text: &[u16]) -> String {
    String::from_utf16(
        &text[..text
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(text.len())],
    )
    .unwrap()
}

impl TrayPlatform for InMemoryTray {
    type Frame = ();

    fn route_to_recorder(&self, copy: bool) -> bool {
        if self.recording.get() {
            self.recorded_copy.set(Some(copy));
            true
        } else {
            false
        }
    }

    fn icon(&self) -> HICON {
        if self.missing_icon.get() {
            null_mut()
        } else {
            std::ptr::dangling_mut()
        }
    }

    fn notify(&self, action: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
        match action {
            NIM_ADD => {
                self.icon_add_attempts.set(self.icon_add_attempts.get() + 1);
                let busy = self.explorer_busy.get();
                if busy != 0 {
                    self.explorer_busy.set(busy - 1);
                    return false;
                }
                self.visible.set(true);
                true
            }
            NIM_MODIFY => {
                if !self.visible.get() {
                    return false;
                }
                if data.uFlags & NIF_INFO != 0 {
                    let (title, message) = (data.szInfoTitle, data.szInfo);
                    self.notices
                        .borrow_mut()
                        .push((utf16(&title), utf16(&message)));
                }
                true
            }
            NIM_DELETE => self.visible.replace(false),
            _ => false,
        }
    }

    fn register(&self, _: HWND, id: i32, mods: u32, key: u32) -> Result<(), std::io::Error> {
        let mut keys = self.keys.borrow_mut();
        if self.reject_register.get() == Some(id) || keys.values().any(|keys| *keys == (mods, key))
        {
            return Err(std::io::Error::from_raw_os_error(1409));
        }
        let _ = keys.insert(id, (mods, key));
        Ok(())
    }

    fn unregister(&self, _: HWND, id: i32) -> Result<(), std::io::Error> {
        if self.reject_unregister.get() == Some(id) {
            return Err(std::io::Error::from_raw_os_error(5));
        }
        let _ = self.keys.borrow_mut().remove(&id);
        Ok(())
    }

    fn set_retry_timer(&self, _: HWND) -> Result<(), std::io::Error> {
        if self.timer_failure.get() {
            return Err(std::io::Error::from_raw_os_error(5));
        }
        self.retry_timer.set(true);
        Ok(())
    }

    fn kill_retry_timer(&self, _: HWND) {
        self.retry_timer.set(false);
    }

    fn capture(&self) -> Result<Self::Frame, String> {
        self.capture_error
            .take()
            .map_or(Ok(()), |error| Err(error.into()))
    }

    fn select(
        &self,
        _: (),
        _: &tracing::Span,
        _: &std::sync::atomic::AtomicBool,
    ) -> Result<capture_win::SelectedImage, String> {
        self.selection_error
            .take()
            .map_or_else(|| Ok(self.selection.take()), |error| Err(error.into()))
    }

    fn cancel_selection(&self) {
        self.cancelled_selection.set(true);
    }

    fn destroy(&self, _: HWND) -> bool {
        if self.destroying_fails.get() {
            return false;
        }
        self.dispatch(WM_DESTROY, 0, 0);
        true
    }

    fn quit(&self) {
        self.quit.set(true);
    }

    fn menu(&self, hwnd: HWND) -> i32 {
        self.menus.set(self.menus.get() + 1);
        show_menu(hwnd, &MENU)
    }
}

#[test]
fn cancelled_queued_capture_finishes_once_and_does_not_cancel_the_next_capture() {
    let platform = InMemoryTray::default();
    let (handle, commands) = platform.setup();
    platform.selection_error.set(Some("下一次框选"));
    handle.trigger(tracing::Span::none()).unwrap();
    handle.mark_selection_cancelled();
    platform.dispatch(WM_APP_CONTROL, 0, 0);
    assert!(matches!(
        commands.try_recv(),
        Ok(Command::CancelledSelection)
    ));
    assert!(commands.try_recv().is_err());
    handle.trigger(tracing::Span::none()).unwrap();
    platform.dispatch(WM_APP_CONTROL, 0, 0);
    assert!(
        matches!(commands.try_recv(), Ok(Command::CaptureFailed(reason)) if reason == "下一次框选")
    );
}
#[test]
fn capture_resolves_to_cancelled_failed_or_selected_without_using_the_desktop() {
    let platform = InMemoryTray::default();
    let (handle, commands) = platform.setup();
    let request = || {
        handle.trigger(tracing::Span::none()).unwrap();
        platform.dispatch(WM_APP_CONTROL, 0, 0);
        commands.try_recv().unwrap()
    };
    assert!(matches!(request(), Command::CancelledSelection));
    platform.capture_error.set(Some("截图源不可用"));
    assert!(matches!(request(), Command::CaptureFailed(reason) if reason == "截图源不可用"));
    platform.selection_error.set(Some("选区不可用"));
    assert!(matches!(request(), Command::CaptureFailed(reason) if reason == "选区不可用"));
    let image = capture_win::BgrImage::from_vec(1, 1, vec![1, 2, 3]).unwrap();
    let work = (-10, 20, 30, 40);
    let _ = platform.selection.replace(Some((image.clone(), work)));
    assert!(matches!(request(), Command::Image(actual, area) if actual == image && area == work));
    assert!(commands.try_recv().is_err());
}

#[test]
fn queued_hotkey_replacement_is_fifo_receives_late_result_and_rolls_back() {
    let platform = InMemoryTray::default();
    let (handle, commands) = platform.setup();
    let replace = |name: &str, copy| {
        let HotkeyReceipt::Late(receipt) =
            handle.exchange_hotkey(name.into(), copy, || Ok(()), |reply| reply.recv_timeout(Duration::ZERO))
        else {
            panic!("未分发的热键请求不能有终态");
        };
        platform.dispatch(WM_APP_CONTROL, 0, 0);
        receipt.try_recv().unwrap()
    };
    assert_eq!(replace(OCR, false), Ok(()));
    assert!(replace("control+alt+c", false)
        .unwrap_err()
        .contains("不能相同"));
    assert!(replace("无效", true).is_err());
    assert!(handle.copy_available("control+alt+c"));
    assert!(!handle.copy_available("无效"));

    platform.reject_register.set(Some(ID_COPY_STANDBY));
    assert!(replace("Ctrl+Alt+N", true)
        .unwrap_err()
        .contains("原快捷键保持有效"));
    assert!(handle.copy_available(COPY));
    platform.reject_register.set(None);

    // 模拟其他程序一旦看到旧键释放就占用其组合。
    platform.reject_register.set(Some(ID_COPY_ACTIVE));
    let HotkeyReceipt::Late(receipt) = handle.exchange_hotkey(
        "Ctrl+Alt+N".into(),
        true,
        || Err("设置文件不可写".into()),
        |reply| reply.recv_timeout(Duration::ZERO),
    ) else {
        panic!("未分发的保存请求不能有终态");
    };
    platform.dispatch(WM_APP_CONTROL, 0, 0);
    assert_eq!(receipt.try_recv().unwrap(), Err("设置文件不可写".into()));
    assert!(handle.copy_available(COPY));
    assert_eq!(platform.keys.borrow().get(&ID_COPY_ACTIVE), parse_hotkey(COPY).ok().as_ref());
    assert!(
        !platform.keys.borrow().contains_key(&ID_COPY_STANDBY),
        "失败后只释放候选热键"
    );
    platform.reject_register.set(None);

    assert_eq!(replace("Ctrl+Alt+N", true), Ok(()));
    assert!(handle.copy_available("Ctrl+Alt+N"));
    assert!(!handle.copy_available(COPY));
    platform.dispatch(WM_HOTKEY, ID_COPY_ACTIVE as usize, 0);
    assert!(commands.try_recv().is_err(), "已注销的旧热键不得触发任务");
    platform.dispatch(WM_HOTKEY, ID_COPY_STANDBY as usize, 0);
    assert!(matches!(
        commands.try_recv(),
        Ok(Command::CopyCaptureRequested)
    ));

    let pending = ["Ctrl+Alt+P", "Ctrl+Alt+Q"].map(|hotkey| {
        let HotkeyReceipt::Late(receipt) =
            handle.exchange_hotkey(hotkey.into(), false, || Ok(()), |reply| reply.recv_timeout(Duration::ZERO))
        else {
            panic!("未分发的热键请求不能有终态");
        };
        receipt
    });
    platform.dispatch(WM_APP_CONTROL, 0, 0);
    for receipt in pending {
        assert_eq!(receipt.try_recv().unwrap(), Ok(()));
    }
    assert_eq!(
        platform.keys.borrow()[&ID_ACTIVE],
        parse_hotkey("Ctrl+Alt+Q").unwrap()
    );
    platform.dispatch(WM_HOTKEY, ID_ACTIVE as usize, 0);
    assert!(matches!(commands.try_recv(), Ok(Command::CaptureRequested)));
}

#[test]
fn recording_routes_registered_keys_to_the_recorder_then_restores_capture() {
    let platform = InMemoryTray::default();
    let (tray, commands) = platform.setup();
    platform.recording.set(true);
    for (id, copy) in [(ID_ACTIVE, false), (ID_COPY_ACTIVE, true)] {
        platform.dispatch(WM_HOTKEY, id as usize, 0);
        assert!(commands.try_recv().is_err(), "录制期间不能发起截图");
        assert_eq!(platform.recorded_copy.take(), Some(copy));
    }
    platform.recording.set(false);
    assert!(tray.ocr_available(OCR) && tray.copy_available(COPY));
    platform.dispatch(WM_HOTKEY, ID_ACTIVE as usize, 0);
    assert!(matches!(commands.try_recv(), Ok(Command::CaptureRequested)));
    platform.dispatch(WM_HOTKEY, ID_COPY_ACTIVE as usize, 0);
    assert!(matches!(commands.try_recv(), Ok(Command::CopyCaptureRequested)));
    platform.destroy(null_mut());
}

#[test]
fn hotkey_received_during_model_wait_is_discarded_even_if_the_task_ends_before_dispatch() {
    let platform = InMemoryTray::default();
    let (tray, commands) = platform.setup();
    tray.publish_busy_hint(Some("等待模型就绪"));
    platform.dispatch(WM_HOTKEY, ID_ACTIVE as usize, 0);
    platform.dispatch(WM_HOTKEY, ID_COPY_ACTIVE as usize, 0);
    tray.publish_busy_hint(None);
    assert!(commands.try_recv().is_err());
    assert!(platform.notices.borrow().iter().any(|notice| notice.1 == "等待模型就绪"));
    platform.dispatch(WM_HOTKEY, ID_COPY_ACTIVE as usize, 0);
    assert!(matches!(commands.try_recv(), Ok(Command::CopyCaptureRequested)));
    platform.destroy(null_mut());
}

#[test]
fn confirmed_hotkey_recovery_and_stop_finish_synchronously() {
    let platform = InMemoryTray {
        reject_register: Cell::new(Some(ID_ACTIVE)),
        ..InMemoryTray::default()
    };
    let (handle, commands) = platform.setup();
    assert!(matches!(
        commands.try_recv(),
        Ok(Command::HotkeyUnavailable(_))
    ));
    platform.reject_register.set(None);
    let replacement = handle.exchange_hotkey("Ctrl+Alt+F12".into(), false, || Ok(()), |reply| {
        platform.dispatch(WM_APP_CONTROL, 0, 0);
        reply.recv_timeout(Duration::ZERO)
    });
    assert!(matches!(replacement, HotkeyReceipt::Done(Ok(()))));
    platform.dispatch(WM_HOTKEY, ID_ACTIVE as usize, 0);
    assert!(matches!(commands.try_recv(), Ok(Command::CaptureRequested)));

    assert_eq!(
        handle.stop_after(|reply| {
            platform.dispatch(WM_APP_CONTROL, 0, 0);
            reply.recv_timeout(Duration::ZERO)
        }),
        Ok(())
    );
    assert!(matches!(commands.try_recv(), Ok(Command::TrayStopped)));
    assert!(!platform.visible.get());
    assert!(platform.keys.borrow().is_empty());
    assert!(handle.trigger(tracing::Span::none()).is_err());
}

#[test]
fn failed_post_rolls_back_only_the_new_control_and_preserves_pending_work() {
    let platform = InMemoryTray::default();
    let (handle, commands) = platform.setup();
    handle.notice("先前请求");
    let mut failing = handle.clone();
    failing.post_control = |_| false;
    assert!(failing.trigger(tracing::Span::none()).is_err());
    assert!(matches!(
        failing.save_hotkey("Ctrl+Alt+P".into(), false, || panic!("投递失败不能写设置")),
        HotkeyReceipt::Done(Err(_))
    ));
    platform.dispatch(WM_APP_CONTROL, 0, 0);
    assert_eq!(
        *platform.notices.borrow(),
        [("秒启工具箱 · 截图 OCR".into(), "先前请求".into())]
    );
    assert!(
        commands.try_recv().is_err(),
        "未投递的截图请求没有晚到副作用"
    );
}

#[test]
fn explorer_restart_retries_until_recovery_or_exhaustion() {
    let platform = InMemoryTray::default();
    let (_handle, _) = platform.setup();
    platform.visible.set(false);
    platform.explorer_busy.set(2);
    platform.dispatch(EXPLORER_RESTART, 0, 0);
    assert!(platform.retry_timer.get());
    platform.dispatch(WM_TIMER, ID_ICON_RETRY, 0);
    assert!(!platform.visible.get());
    platform.dispatch(WM_TIMER, ID_ICON_RETRY, 0);
    assert!(platform.visible.get());
    assert!(!platform.retry_timer.get());

    platform.visible.set(false);
    platform.explorer_busy.set(20);
    platform.dispatch(EXPLORER_RESTART, 0, 0);
    let attempts = platform.icon_add_attempts.get();
    for _ in 0..10 {
        platform.dispatch(WM_TIMER, ID_ICON_RETRY, 0);
    }
    assert_eq!(
        platform.icon_add_attempts.get() - attempts,
        usize::from(ICON_RETRY_LIMIT)
    );
    assert!(!platform.retry_timer.get());
    assert!(!platform.visible.get());

    platform.timer_failure.set(true);
    platform.dispatch(EXPLORER_RESTART, 0, 0);
    let attempts = platform.icon_add_attempts.get();
    platform.dispatch(WM_TIMER, ID_ICON_RETRY, 0);
    assert_eq!(platform.icon_add_attempts.get(), attempts);
}

#[test]
fn initialization_keeps_primary_hotkey_independent_and_respects_icon_deadline() {
    let platform = InMemoryTray::default();
    let (duplicate, commands) = config(OCR, "control+alt+o", false);
    platform.explorer_busy.set(2);
    let waits = RefCell::new(vec![]);
    let handle = platform
        .initialize(
            duplicate,
            || Duration::ZERO,
            |interval| waits.borrow_mut().push(interval),
        )
        .unwrap();
    assert_eq!(*waits.borrow(), [Duration::from_millis(250); 2]);
    assert!(!handle.copy_available(OCR));
    assert!(
        matches!(commands.try_recv(), Ok(Command::HotkeyUnavailable(reason)) if reason.contains("图片复制"))
    );
    assert_eq!(platform.notices.borrow()[0].1, "已启动，按 Ctrl+Alt+O 截图");
    platform.dispatch(WM_HOTKEY, ID_ACTIVE as usize, 0);
    assert!(matches!(commands.try_recv(), Ok(Command::CaptureRequested)));
    platform.destroy(null_mut());

    let missing = InMemoryTray {
        missing_icon: Cell::new(true),
        ..InMemoryTray::default()
    };
    let (config, requests) = config(OCR, COPY, true);
    let handle = missing
        .initialize(
            config,
            || Duration::from_millis(4800),
            |_| panic!("初始化预算不足，不应继续等待"),
        )
        .unwrap();
    assert!(handle.copy_available(COPY));
    assert!(!missing.visible.get());
    missing.dispatch(WM_HOTKEY, ID_ACTIVE as usize, 0);
    assert!(matches!(requests.try_recv(), Ok(Command::CaptureRequested)));
    missing.destroy(null_mut());
}

#[test]
fn failed_primary_registration_still_allows_copy_to_start() {
    let platform = InMemoryTray {
        reject_register: Cell::new(Some(ID_ACTIVE)),
        ..InMemoryTray::default()
    };
    let ((handle, commands), events) = crate::service::record_test_logs(|| platform.setup());
    assert!(events.iter().any(|event| {
        event.get("event").is_some_and(|name| name == "ocr_hotkey_unavailable")
            && event.get("error_code").is_some_and(|code| code == "1409")
    }));
    let root = tempfile::tempdir().unwrap();
    let (mut service, _, _) = crate::service::service_fixture(root.path());
    service.tray = handle;
    let status = |service: &crate::service::Service| {
        service.status_with_autostart(&Ok(crate::service::autostart::AutostartValue::Absent))
    };
    assert!(
        matches!(commands.try_recv(), Ok(Command::HotkeyUnavailable(reason)) if reason.contains("后台服务仍在运行"))
    );
    let failed = status(&service);
    assert_eq!(failed["hotkey"], OCR);
    assert_eq!(failed["hotkey_available"], false);
    assert_eq!(failed["copy_available"], true);
    assert!(platform.notices.borrow().is_empty());
    platform.dispatch(WM_HOTKEY, ID_COPY_ACTIVE as usize, 0);
    assert!(matches!(
        commands.try_recv(),
        Ok(Command::CopyCaptureRequested)
    ));

    platform.reject_register.set(None);
    let replacement = "Ctrl+Alt+Q";
    let HotkeyReceipt::Late(receipt) =
        service.tray.exchange_hotkey(replacement.into(), false, || Ok(()), |reply| {
            reply.recv_timeout(Duration::ZERO)
        })
    else {
        panic!("未分发的热键请求不能有终态");
    };
    platform.dispatch(WM_APP_CONTROL, 0, 0);
    assert_eq!(receipt.try_recv().unwrap(), Ok(()));
    assert_eq!(status(&service)["hotkey_available"], false);
    service.settings.hotkey = replacement.into();
    let restored = status(&service);
    assert_eq!(restored["hotkey"], replacement);
    assert_eq!(restored["hotkey_available"], true);
    assert_eq!(restored["copy_available"], true);
    platform.dispatch(WM_HOTKEY, ID_ACTIVE as usize, 0);
    assert!(matches!(commands.try_recv(), Ok(Command::CaptureRequested)));

    service.exit_preparing = true;
    assert_eq!(status(&service)["hotkey_available"], false);
    service.exit_preparing = false;
    platform.destroy(null_mut());
    assert_eq!(status(&service)["hotkey_available"], false);
}

#[test]
fn stop_acknowledges_only_destroyed_window_and_cleanup_rejects_late_work() {
    let platform = InMemoryTray::default();
    let (handle, commands) = platform.setup();
    let (tx, rx) = mpsc::sync_channel(1);
    handle.send(Control::Stop(tx)).unwrap();
    platform.destroying_fails.set(true);
    platform.dispatch(WM_APP_CONTROL, 0, 0);
    assert!(rx.try_recv().is_err());
    assert!(handle.is_available());
    let mut failing = handle.clone();
    failing.post_control = |_| false;
    assert!(failing
        .stop_with(Duration::ZERO)
        .unwrap_err()
        .contains("尚未确认清理"));

    platform.destroying_fails.set(false);
    let (tx, rx) = mpsc::sync_channel(1);
    handle.send(Control::Stop(tx)).unwrap();
    handle.notice("退出后不得发送");
    platform.dispatch(WM_APP_CONTROL, 0, 0);
    assert_eq!(rx.try_recv(), Ok(()), "清理完成后才确认停止");
    assert!(platform.cancelled_selection.get());
    assert!(platform.quit.get());
    assert!(!platform.visible.get());
    assert!(platform.keys.borrow().is_empty());
    assert!(platform.notices.borrow().is_empty());
    assert!(matches!(commands.try_recv(), Ok(Command::TrayStopped)));
    assert!(handle.trigger(tracing::Span::none()).is_err());
}

#[test]
fn message_loop_failure_reports_unavailable_after_removing_icon_and_keys() {
    let platform = InMemoryTray::default();
    let (handle, commands) = platform.setup();
    assert!(!finish_message_loop(&platform, null_mut(), 1));
    assert!(handle.is_available());
    assert!(finish_message_loop(&platform, null_mut(), -1));
    assert!(matches!(commands.try_recv(), Ok(Command::TrayStopped)));
    assert!(
        matches!(commands.try_recv(), Ok(Command::HotkeyUnavailable(reason)) if reason.contains("消息循环失败"))
    );
    assert!(!handle.is_available());
    assert!(!platform.visible.get());
    assert!(platform.keys.borrow().is_empty());
}

#[test]
fn primary_click_and_open_menu_item_both_activate_the_main_window() {
    let platform = InMemoryTray::default();
    let (_handle, commands) = platform.setup();
    platform.dispatch(WM_APP_TRAY, 1, WM_LBUTTONUP as LPARAM);
    assert!(matches!(commands.try_recv(), Ok(Command::OpenMain)));
    assert!(commands.try_recv().is_err());
    assert_eq!(platform.menus.get(), 0);
    SHELL_MENU.with(|shell| shell.selection.set(5));
    platform.dispatch(WM_APP_TRAY, 1, WM_RBUTTONUP as LPARAM);
    assert_eq!(platform.menus.get(), 1);
    assert!(matches!(commands.try_recv(), Ok(Command::OpenMain)));
    // 菜单已同步结算；迟到的系统通知或下一次取消都不能再次唤起。
    platform.dispatch(windows_sys::Win32::UI::WindowsAndMessaging::WM_COMMAND, 5, 0);
    platform.dispatch(WM_APP_TRAY, 1, WM_RBUTTONUP as LPARAM);
    assert!(commands.try_recv().is_err());
}

#[test]
fn tray_routes_menu_hotkey_and_power_messages_to_correct_consumers() {
    let platform = InMemoryTray::default();
    let (mut config, commands) = config(OCR, COPY, true);
    let (send_clock, clock) = mpsc::channel();
    config.update_clock = Some(send_clock);
    let _handle = platform
        .initialize(config, || Duration::ZERO, |_| {})
        .unwrap();
    assert!(platform
        .route(WM_APP_TRAY, 0, WM_RBUTTONUP as LPARAM)
        .is_some());
    assert!(platform.route(WM_APP_TRAY, 0, -1).is_none());
    assert_eq!(platform.menus.get(), 1);
    for (id, _, flags) in menu_items(true) {
        assert_eq!(flags & MF_CHECKED != 0, id == 3);
        SHELL_MENU.with(|shell| shell.selection.set(i32::try_from(id).unwrap()));
        platform.dispatch(WM_APP_TRAY, 1, WM_RBUTTONUP as LPARAM);
    }
    assert!(menu_items(false).all(|(_, _, flags)| flags & MF_CHECKED == 0));
    SHELL_MENU.with(|shell| shell.selection.set(99));
    platform.dispatch(WM_APP_TRAY, 1, WM_RBUTTONUP as LPARAM);
    assert!(matches!(commands.try_recv(), Ok(Command::OpenMain)));
    assert!(matches!(commands.try_recv(), Ok(Command::CaptureRequested)));
    assert!(matches!(commands.try_recv(), Ok(Command::OpenSettings)));
    assert!(matches!(commands.try_recv(), Ok(Command::ToggleAutostart)));
    assert!(matches!(commands.try_recv(), Ok(Command::ExitRequested)));
    assert!(commands.try_recv().is_err());

    assert_eq!(
        platform.route(WM_POWERBROADCAST, PBT_APMSUSPEND as usize, 0),
        Some(1)
    );
    platform.dispatch(WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC as usize, 0);
    platform.dispatch(WM_TIMECHANGE, 0, 0);
    platform.dispatch(WM_POWERBROADCAST, usize::MAX, 0);
    assert!(matches!(clock.try_recv(), Ok(ClockEvent::Suspended)));
    assert!(matches!(clock.try_recv(), Ok(ClockEvent::Resumed(_))));
    assert!(matches!(clock.try_recv(), Ok(ClockEvent::Changed(_))));
    assert!(clock.try_recv().is_err());
    platform.dispatch(WM_CLOSE, 0, 0);
    assert!(matches!(commands.try_recv(), Ok(Command::TrayStopped)));
}

#[cfg(feature = "perf-tracing")]
#[test]
fn successful_image_copy_notice_retains_its_text_alongside_normal_notices() {
    let platform = InMemoryTray::default();
    let (handle, _) = platform.setup();
    handle.notice("普通通知");
    handle.notice_copy_success("已复制截图".into(), tracing::Span::none());
    platform.dispatch(WM_APP_CONTROL, 0, 0);
    let notices = platform.notices.borrow();
    assert_eq!(notices[0].1, "普通通知");
    assert_eq!(notices[1].1, "已复制截图");
}
