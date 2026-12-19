//! 窗口定位与系统主题的 Win32 支撑：光标位置、居中与深浅色读取（自 gui.rs 拆分）。
/// 光标的屏幕坐标（物理像素）。拖动必须基于屏幕坐标：窗口自身移动不会改变它，因此不会出现
/// “移动窗口 → 局部坐标回跳 → 窗口被拉回去”的反馈抖动。
#[cfg(windows)]
pub(super) fn pointer_position() -> Option<(f64, f64)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    screen_pointer(|point| {
        // SAFETY: point 是有效的栈上 POINT；调用只向它写入光标坐标。
        unsafe { GetCursorPos(point) }
    })
}

#[cfg(windows)]
fn screen_pointer(
    query: impl FnOnce(&mut windows_sys::Win32::Foundation::POINT) -> i32,
) -> Option<(f64, f64)> {
    cursor_point(query).map(|point| (f64::from(point.x), f64::from(point.y)))
}

#[cfg(windows)]
fn cursor_point(
    query: impl FnOnce(&mut windows_sys::Win32::Foundation::POINT) -> i32,
) -> Option<windows_sys::Win32::Foundation::POINT> {
    let mut point = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    (query(&mut point) != 0).then_some(point)
}

#[cfg(not(windows))]
pub(super) fn pointer_position() -> Option<(f64, f64)> {
    None
}

/// 监视器 API 在 windows-sys 的 `Win32_Graphics_Gdi` 特性下，本 crate 未启用该特性，
/// 因此在 gui 内声明最小 FFI（user32），避免改 Cargo.toml。
#[cfg(windows)]
mod win32_monitor {
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    /// MONITORINFO：字段名仅为 Rust 侧标识，ABI 布局由 `repr(C)` 的字段顺序与类型决定，
    /// 因此按 Rust 命名惯例写；Win32 的 `cbSize`/`rcMonitor`/`rcWork`/`dwFlags` 语义见各字段注释。
    #[repr(C)]
    pub(super) struct MonitorInfo {
        /// cbSize：调用方必须填入结构体字节数
        pub cb_size: u32,
        /// rcMonitor：监视器完整矩形
        pub rc_monitor: RECT,
        /// rcWork：监视器工作区矩形（排除任务栏）
        pub rc_work: RECT,
        /// dwFlags：MONITORINFOF_* 标志
        pub dw_flags: u32,
    }
    pub(super) type HMonitor = *mut core::ffi::c_void;
    /// MONITOR_DEFAULTTONEAREST：取包含点/窗口的最近监视器
    pub(super) const MONITOR_DEFAULTTONEAREST: u32 = 2;
    extern "system" {
        pub(super) fn MonitorFromWindow(hwnd: HWND, dw_flags: u32) -> HMonitor;
        pub(super) fn MonitorFromPoint(pt: POINT, dw_flags: u32) -> HMonitor;
        pub(super) fn GetMonitorInfoW(hmonitor: HMonitor, lpmi: *mut MonitorInfo) -> i32;
    }
}

/// 启动时把窗口居中：基于当前/光标所在监视器的工作区计算对称留白，
/// 满足 AGENTS「主窗口启动时居中显示在当前显示器中央」（多显示器下不固定主屏）。
#[cfg(windows)]
pub(super) fn center_window(window: &slint::Window) {
    use win32_monitor::{GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow};
    let work = monitor_work_area(
        // SAFETY: GetForegroundWindow 只查询句柄，不产生所有权。
        || unsafe { GetForegroundWindow() },
        |point| {
            // SAFETY: point 是有效且可写的 POINT。
            unsafe { GetCursorPos(point) }
        },
        |point, flags| {
            // SAFETY: point 是刚读取的光标坐标；调用只读该值。
            unsafe { MonitorFromPoint(point, flags) }
        },
        |foreground, flags| {
            // SAFETY: monitor_work_area 已判空；调用只读取该句柄。
            unsafe { MonitorFromWindow(foreground, flags) }
        },
        |monitor, info| {
            // SAFETY: monitor 是刚取得的非空 HMONITOR；info 是有效可写缓冲区，
            // cb_size 已按 ABI 要求填好。
            unsafe { GetMonitorInfoW(monitor, info) }
        },
    );
    place_in_work_area(
        work,
        || window.size(),
        || window.position(),
        |position| window.set_position(position),
    );
}

#[cfg(windows)]
fn place_in_work_area(
    work: Option<windows_sys::Win32::Foundation::RECT>,
    size: impl FnOnce() -> slint::PhysicalSize,
    current: impl FnOnce() -> slint::PhysicalPosition,
    move_window: impl FnOnce(slint::PhysicalPosition),
) {
    if let Some(work) = work {
        let position = centered_position(work, size());
        if current() != position {
            move_window(position);
        }
    }
}

#[cfg(windows)]
fn monitor_work_area(
    foreground: impl FnOnce() -> windows_sys::Win32::Foundation::HWND,
    cursor: impl FnOnce(&mut windows_sys::Win32::Foundation::POINT) -> i32,
    from_point: impl FnOnce(windows_sys::Win32::Foundation::POINT, u32) -> win32_monitor::HMonitor,
    from_window: impl FnOnce(windows_sys::Win32::Foundation::HWND, u32) -> win32_monitor::HMonitor,
    query: impl FnOnce(win32_monitor::HMonitor, &mut win32_monitor::MonitorInfo) -> i32,
) -> Option<windows_sys::Win32::Foundation::RECT> {
    use win32_monitor::{MonitorInfo, MONITOR_DEFAULTTONEAREST};
    use windows_sys::Win32::Foundation::RECT;
    // 优先当前前台窗口所在监视器；没有前台窗口时退到光标所在监视器。
    let foreground = foreground();
    let monitor = if foreground.is_null() {
        from_point(cursor_point(cursor)?, MONITOR_DEFAULTTONEAREST)
    } else {
        from_window(foreground, MONITOR_DEFAULTTONEAREST)
    };
    if monitor.is_null() {
        return None;
    }
    // Win32 ABI 要求的 cbSize：结构体仅数十字节，饱和兜底不可能触发。
    let cb_size = u32::try_from(std::mem::size_of::<MonitorInfo>()).unwrap_or(u32::MAX);
    let mut info = MonitorInfo {
        cb_size,
        rc_monitor: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        rc_work: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        dw_flags: 0,
    };
    (query(monitor, &mut info) != 0).then_some(info.rc_work)
}

#[cfg(windows)]
fn centered_position(
    work: windows_sys::Win32::Foundation::RECT,
    size: slint::PhysicalSize,
) -> slint::PhysicalPosition {
    // 窗口尺寸远小于 i32 上限；饱和转换仅防御性兜底（显示用途）。
    let width = i32::try_from(size.width).unwrap_or(i32::MAX);
    let height = i32::try_from(size.height).unwrap_or(i32::MAX);
    // 在监视器工作区内居中，并夹回工作区，避免压住任务栏或跑到屏幕外
    let x = work.left + ((work.right - work.left) - width) / 2;
    let y = work.top + ((work.bottom - work.top) - height) / 2;
    let x = x.clamp(work.left, (work.right - width).max(work.left));
    let y = y.clamp(work.top, (work.bottom - height).max(work.top));
    slint::PhysicalPosition::new(x, y)
}

#[cfg(not(windows))]
pub(super) fn center_window(_window: &slint::Window) {}

/// 读取系统“应用使用浅色主题”设置，供自绘配色在“跟随系统”时保持一致。
#[cfg(windows)]
pub(super) fn system_dark() -> bool {
    use windows_sys::Win32::System::Registry::RegGetValueW;
    read_dark_theme(|root, path, name, value_filter, value, size| {
        // SAFETY: path/name 都以 NUL 结尾，value/size 是配套的 DWORD 输出缓冲区。
        unsafe {
            RegGetValueW(
                root,
                path.as_ptr(),
                name.as_ptr(),
                value_filter,
                std::ptr::null_mut(),
                (value as *mut u32).cast(),
                size,
            )
        }
    })
}

#[cfg(windows)]
fn read_dark_theme(
    query: impl FnOnce(
        windows_sys::Win32::System::Registry::HKEY,
        &[u16],
        &[u16],
        u32,
        &mut u32,
        &mut u32,
    ) -> u32,
) -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let path: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let name: Vec<u16> = "AppsUseLightTheme"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut value: u32 = 1;
    // DWORD 缓冲区大小恒为 4，饱和兜底不可能触发。
    let mut size = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(u32::MAX);
    let status = query(
        HKEY_CURRENT_USER,
        &path,
        &name,
        RRF_RT_REG_DWORD,
        &mut value,
        &mut size,
    );
    let dark = status == 0 && value == 0;
    tracing::debug!(
        component = "system_theme",
        event = "theme_registry_read",
        root = "HKCU",
        subkey = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        value_name = "AppsUseLightTheme",
        view = "default",
        value_type = "DWORD",
        status,
        value = if status == 0 { Some(value) } else { None },
        effective_dark = dark,
        "读取系统主题设置"
    );
    dark
}

#[cfg(not(windows))]
pub(super) fn system_dark() -> bool {
    false
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::ptr::{dangling_mut, null_mut};
    use windows_sys::Win32::Foundation::{POINT, RECT};

    #[test]
    fn drag_reads_negative_screen_coordinates_and_does_not_jump_to_a_failed_sample() {
        assert_eq!(
            screen_pointer(|point| {
                point.x = -920;
                point.y = -140;
                1
            }),
            Some((-920.0, -140.0))
        );
        assert_eq!(
            screen_pointer(|point| {
                // API 失败时，即使留下坐标也不能将其用作拖动锚点。
                point.x = 340;
                0
            }),
            None
        );
    }

    #[test]
    fn centers_in_secondary_work_area_and_pins_oversized_window_to_its_edges() {
        let work = RECT {
            left: -1800,
            top: 40,
            right: -200,
            bottom: 940,
        };
        assert_eq!(
            centered_position(work, slint::PhysicalSize::new(600, 500)),
            slint::PhysicalPosition::new(-1300, 240)
        );
        assert_eq!(
            centered_position(work, slint::PhysicalSize::new(2000, 1000)),
            slint::PhysicalPosition::new(-1800, 40)
        );
    }

    #[test]
    fn monitor_choice_prefers_foreground_and_uses_only_the_work_area() {
        let window = dangling_mut::<u8>().cast();
        let foreground = monitor_work_area(
            || window,
            |_| panic!("已有前台窗口时不应查询光标"),
            |_, _| panic!("已有前台窗口时不能改选光标所在屏幕"),
            |_, flags| {
                if flags == win32_monitor::MONITOR_DEFAULTTONEAREST {
                    window
                } else {
                    null_mut()
                }
            },
            |_, info| {
                info.rc_monitor = RECT {
                    left: -1920,
                    top: 0,
                    right: 0,
                    bottom: 1080,
                };
                info.rc_work = RECT {
                    left: -1920,
                    top: 40,
                    right: 0,
                    bottom: 1080,
                };
                1
            },
        )
        .unwrap();
        assert_eq!(foreground.top, 40);

        let cursor = monitor_work_area(
            null_mut,
            |point| {
                *point = POINT { x: -900, y: 300 };
                1
            },
            |point, flags| {
                if point.x < 0 && flags == win32_monitor::MONITOR_DEFAULTTONEAREST {
                    window
                } else {
                    null_mut()
                }
            },
            |_, _| panic!("无前台窗口时应使用光标坐标"),
            |_, info| {
                info.rc_work = RECT {
                    left: -1000,
                    top: 0,
                    right: 0,
                    bottom: 800,
                };
                1
            },
        )
        .unwrap();
        assert_eq!(cursor.left, -1000);
    }

    #[test]
    fn failed_display_queries_leave_the_window_position_unchanged() {
        assert!(monitor_work_area(
            null_mut,
            |_| 0,
            |_, _| panic!("无可用光标"),
            |_, _| panic!("无前台窗口"),
            |_, _| panic!("无监视器"),
        )
        .is_none());
        assert!(monitor_work_area(
            || dangling_mut::<u8>().cast(),
            |_| panic!("已有前台窗口"),
            |_, _| null_mut(),
            |_, _| null_mut(),
            |_, _| panic!("无监视器"),
        )
        .is_none());
        assert!(monitor_work_area(
            || dangling_mut::<u8>().cast(),
            |_| panic!("已有前台窗口"),
            |_, _| null_mut(),
            |_, _| dangling_mut::<u8>().cast(),
            |_, _| 0,
        )
        .is_none());
    }

    #[test]
    fn placement_corrects_native_position_changes_but_does_not_move_an_already_centered_window() {
        use std::cell::Cell;
        let work = RECT {
            left: 100,
            top: 100,
            right: 1700,
            bottom: 1000,
        };
        let pos = Cell::new(slint::PhysicalPosition::new(0, 0));
        place_in_work_area(
            Some(work),
            || slint::PhysicalSize::new(600, 500),
            || pos.get(),
            |value| pos.set(value),
        );
        assert_eq!(pos.get(), slint::PhysicalPosition::new(600, 300));
        place_in_work_area(
            Some(work),
            || slint::PhysicalSize::new(600, 500),
            || pos.get(),
            |_| panic!("已居中时不触发原生移动"),
        );
        place_in_work_area(
            None,
            || panic!("无工作区不查询窗口尺寸"),
            || panic!("无工作区不查询窗口位置"),
            |_| panic!("无工作区时不能任意移动窗口"),
        );
    }

    #[test]
    fn only_a_successful_dark_preference_enables_dark_mode() {
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
        for (status, user_value, expected) in [(0, 0, true), (0, 1, false), (5, 0, false)] {
            let (dark, events) = super::super::tests::record_gui_logs(|| {
                read_dark_theme(|root, _, _, types, result, _| {
                    if root != HKEY_CURRENT_USER {
                        // 模拟计算机级偏好与当前用户相反。
                        *result = 1 - user_value;
                        return 0;
                    }
                    if types != RRF_RT_REG_DWORD {
                        return 13; // 模拟拒绝跨类型读取。
                    }
                    *result = user_value;
                    status
                })
            });
            assert_eq!(dark, expected);
            let read = events
                .iter()
                .find(|event| {
                    event
                        .fields
                        .get("event")
                        .is_some_and(|event| event == "theme_registry_read")
                })
                .unwrap();
            assert_eq!(read.fields["status"], status.to_string());
            assert_eq!(read.fields["effective_dark"], expected.to_string());
            if status == 0 {
                assert_eq!(read.fields["value"], user_value.to_string());
            } else {
                assert!(
                    !read.fields.contains_key("value"),
                    "拒绝访问时不能把残留缓冲值写入诊断"
                );
            }
        }
    }
}
