//! 保留「最小化到托盘」的窗口和草稿；恢复入口由统一后台的托盘提供。
use slint::winit_030::{
    winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    WinitWindowAccessor,
};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{IsIconic, IsWindowVisible, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW},
};

fn with_native_handle(
    handle: Option<RawWindowHandle>,
    change_visibility: impl FnOnce(HWND),
) -> bool {
    let Some(RawWindowHandle::Win32(window)) = handle else {
        return false;
    };
    change_visibility(window.hwnd.get() as HWND);
    true
}

fn show_native(window: &slint::Window, command: i32) -> bool {
    window
        .with_winit_window(|window| {
            with_native_handle(
                window.window_handle().ok().map(|handle| handle.as_raw()),
                |hwnd| {
                    // SW_SHOW 会保留最小化状态。只有最小化窗口需要 SW_RESTORE，不能把最大化窗口变小。
                    // SAFETY: 经 winit 取得的句柄在本次主线程回调内有效。
                    let command = if command == SW_SHOW && unsafe { IsIconic(hwnd) } != 0 {
                        SW_RESTORE
                    } else {
                        command
                    };
                    // SAFETY: 窗口仍由 Slint 持有，在窗口线程同步切换显示状态。
                    unsafe { ShowWindow(hwnd, command) };
                },
            )
        })
        .unwrap_or(false)
}

pub(super) fn visible(window: &slint::Window) -> bool {
    window.with_winit_window(|window| {
        if let Ok(handle) = window.window_handle() {
            if let RawWindowHandle::Win32(handle) = handle.as_raw() {
                let hwnd = handle.hwnd.get() as HWND;
                // SAFETY: winit 持有此窗口，查询期间句柄有效。
                return unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 };
            }
        }
        false
    }).unwrap_or(false)
}

pub(super) fn hide(window: &slint::Window) -> bool {
    show_native(window, SW_HIDE)
}

pub(super) fn restore(window: &slint::Window) -> bool {
    show_native(window, SW_SHOW)
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::winit_030::winit::raw_window_handle::{Win32WindowHandle, XlibWindowHandle};
    use std::num::NonZeroIsize;

    #[test]
    fn hiding_refuses_missing_or_non_win32_window() {
        assert!(!with_native_handle(None, |_| panic!(
            "无句柄不得调用系统接口"
        )));
        assert!(!with_native_handle(
            Some(RawWindowHandle::Xlib(XlibWindowHandle::new(1))),
            |_| panic!("非 Win32 句柄不得调用系统接口")
        ));
        let hwnd = NonZeroIsize::new(42).unwrap();
        let mut hidden = None;
        assert!(with_native_handle(
            Some(RawWindowHandle::Win32(Win32WindowHandle::new(hwnd))),
            |target| {
                hidden = Some(target as isize);
            }
        ));
        assert_eq!(hidden, Some(hwnd.get()));
    }
}
