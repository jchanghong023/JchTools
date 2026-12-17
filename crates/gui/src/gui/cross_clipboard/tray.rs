//! 只在用户选择最小化到托盘时安装回调，复用主窗口的消息循环。
use slint::winit_030::{
    winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    WinitWindowAccessor,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Shell::{
            DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconW, NIF_ICON,
            NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
        },
        WindowsAndMessaging::{
            LoadIconW, RegisterWindowMessageW, SendMessageW, SetForegroundWindow, ShowWindow,
            ICON_SMALL, IDI_APPLICATION, SW_HIDE, SW_SHOW, WM_APP, WM_GETICON, WM_LBUTTONUP,
            WM_NCDESTROY, WM_RBUTTONUP,
        },
    },
};

const CALLBACK: u32 = WM_APP + 0x425;

fn icon(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or_default(),
        hWnd: hwnd,
        uID: CALLBACK,
        ..Default::default()
    }
}

fn remove_icon(hwnd: HWND, id: usize) {
    let data = icon(hwnd);
    // SAFETY: 调用者在窗口线程，并持有仍有效的窗口句柄。
    if unsafe { RemoveWindowSubclass(hwnd, Some(notify), id) } != 0 {
        // SAFETY: data 是与注册时相同的窗口和图标标识。
        unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const data) };
    }
}

pub(super) fn remove(window: &slint::Window) {
    let _ = window.with_winit_window(|window| {
        let Ok(handle) = window.window_handle() else {
            return;
        };
        if let RawWindowHandle::Win32(handle) = handle.as_raw() {
            remove_icon(handle.hwnd.get() as HWND, CALLBACK as usize);
        }
    });
}

unsafe extern "system" fn notify(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    restart: usize,
) -> LRESULT {
    let clicked =
        msg == CALLBACK && w == id && matches!(u32::try_from(l), Ok(WM_LBUTTONUP | WM_RBUTTONUP));
    // 资源管理器重启时图标会丢失，重新显示窗口以保证仍有入口。
    let restore = clicked || msg as usize == restart;
    if restore || msg == WM_NCDESTROY {
        remove_icon(hwnd, id);
        if restore {
            // SAFETY: 回调仍在该窗口的消息线程上，窗口未销毁。
            unsafe {
                ShowWindow(hwnd, SW_SHOW);
            }
            if clicked {
                // SAFETY: 用户主动从托盘恢复当前窗口。
                unsafe {
                    SetForegroundWindow(hwnd);
                }
                return 0;
            }
        }
    }
    // SAFETY: 原样转发当前子类消息给后续处理器。
    unsafe { DefSubclassProc(hwnd, msg, w, l) }
}

pub(super) fn hide(window: &slint::Window) -> bool {
    window
        .with_winit_window(|window| {
            let Ok(handle) = window.window_handle() else {
                return false;
            };
            let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                return false;
            };
            let hwnd = handle.hwnd.get() as HWND;
            // SAFETY: 固定的以零结束的 UTF-16 消息名。
            let restart = unsafe { RegisterWindowMessageW(windows_sys::w!("TaskbarCreated")) };
            if restart == 0 {
                return false;
            }
            let mut data = icon(hwnd);
            data.uCallbackMessage = CALLBACK;
            data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            // SAFETY: 主窗口句柄在闭包中有效；WM_GETICON 返回借用图标，不转移所有权。
            data.hIcon = unsafe { SendMessageW(hwnd, WM_GETICON, ICON_SMALL as usize, 0) } as _;
            if data.hIcon.is_null() {
                // SAFETY: 系统内置共享图标，无需销毁。
                data.hIcon = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) };
            }
            for (unit, ch) in data
                .szTip
                .iter_mut()
                .zip("秒启工具箱 · 跨机剪贴板（点击恢复）".encode_utf16())
            {
                *unit = ch;
            }
            let id = CALLBACK as usize;
            // SAFETY: 仅在窗口所属线程注册静态过程，附加数据是消息编号而非指针。
            if unsafe { SetWindowSubclass(hwnd, Some(notify), id, restart as usize) } == 0 {
                return false;
            }
            // SAFETY: 结构体完整初始化，系统在返回之前复制图标信息。
            if unsafe { Shell_NotifyIconW(NIM_ADD, &raw const data) } == 0 {
                // SAFETY: 添加失败，解除刚注册的子类过程，不隐藏窗口。
                unsafe {
                    RemoveWindowSubclass(hwnd, Some(notify), id);
                }
                return false;
            }
            // SAFETY: 有可用的托盘恢复入口后才隐藏，窗口仍由 Slint 持有。
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
            true
        })
        .unwrap_or(false)
}
