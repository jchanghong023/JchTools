//! 保留「最小化到托盘」的窗口和草稿；恢复入口由统一后台的托盘提供。
use slint::winit_030::{
    winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    WinitWindowAccessor,
};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOW},
};

fn show_native(window: &slint::Window, command: i32) -> bool {
    window
        .with_winit_window(|window| {
            let Ok(handle) = window.window_handle() else {
                return false;
            };
            let RawWindowHandle::Win32(window) = handle.as_raw() else {
                return false;
            };
            // SAFETY: 正在窗口消息线程，经 winit 取得有效窗口；Slint 仍持有窗口及页面状态。
            unsafe { ShowWindow(window.hwnd.get() as HWND, command) };
            true
        })
        .unwrap_or(false)
}

pub(super) fn hide(window: &slint::Window) -> bool {
    show_native(window, SW_HIDE)
}

pub(super) fn restore(window: &slint::Window) -> bool {
    show_native(window, SW_SHOW)
}
