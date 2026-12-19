//! 保留「最小化到托盘」的窗口和草稿；恢复入口由统一后台的托盘提供。
use slint::winit_030::{
    winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    WinitWindowAccessor,
};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOW},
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
                    // SAFETY: 正在窗口消息线程，经 winit 取得有效窗口；Slint 仍持有窗口及页面状态。
                    unsafe { ShowWindow(hwnd, command) };
                },
            )
        })
        .unwrap_or(false)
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
