//! 截图前隐藏本应用可见顶层窗并按隐藏前状态恢复（S9-11 完整路径比对）。

use super::{error, image_belongs_to_main, MAIN_EXE_IMAGE};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed,
    ShowWindow, GW_OWNER, SHOW_WINDOW_CMD, SW_HIDE, SW_MAXIMIZE, SW_SHOW, SW_SHOWMINNOACTIVE,
    WNDENUMPROC,
};

/// 暂时隐藏本应用的可见顶层窗；截图完成后按隐藏前的窗口状态恢复。
///
/// 恢复语义（行为修复）：隐藏前最小化的窗口必须以 `SW_SHOWMINNOACTIVE` 恢复
/// ——保持最小化且不抢焦点；旧实现一律 `SW_SHOW`/`SW_MAXIMIZE`，会把用户
/// 截图前最小化的窗口强行还原成正常可见并激活，最小化状态丢失。列表里只会
/// 出现无归属（`GW_OWNER` 为空）的顶层窗（`hide_own_window` 过滤掉可见性
/// 不符与有归属的工具/对话框窗口），三种恢复命令对它们语义完备。
#[derive(Clone, Copy)]
enum RestoreState {
    /// 隐藏前最小化（`IsIconic`）。
    Minimized,
    /// 隐藏前最大化（`IsZoomed`）。
    Maximized,
    /// 隐藏前普通可见。
    Normal,
}

/// 由窗口当前状态判定恢复命令（隐藏期间用户无法操作该窗口，状态稳定）。
fn restore_state(minimized: bool, maximized: impl FnOnce() -> bool) -> RestoreState {
    if minimized {
        RestoreState::Minimized
    } else if maximized() {
        RestoreState::Maximized
    } else {
        RestoreState::Normal
    }
}

/// 恢复命令（ShowWindow）：SW_SHOWMINNOACTIVE / SW_MAXIMIZE / SW_SHOW。
fn restore_command(state: RestoreState) -> SHOW_WINDOW_CMD {
    match state {
        RestoreState::Minimized => SW_SHOWMINNOACTIVE,
        RestoreState::Maximized => SW_MAXIMIZE,
        RestoreState::Normal => SW_SHOW,
    }
}

struct WindowCalls {
    enumerate: unsafe extern "system" fn(WNDENUMPROC, isize) -> i32,
    visible: unsafe extern "system" fn(HWND) -> i32,
    window: unsafe extern "system" fn(HWND, u32) -> HWND,
    window_pid: unsafe extern "system" fn(HWND, *mut u32) -> u32,
    current_pid: unsafe extern "system" fn() -> u32,
    iconic: unsafe extern "system" fn(HWND) -> i32,
    zoomed: unsafe extern "system" fn(HWND) -> i32,
    show: unsafe extern "system" fn(HWND, SHOW_WINDOW_CMD) -> i32,
    open_process: unsafe extern "system" fn(u32, i32, u32) -> HANDLE,
    process_image: unsafe extern "system" fn(HANDLE, u32, *mut u16, *mut u32) -> i32,
    close_process: unsafe extern "system" fn(HANDLE) -> i32,
}

const WINDOWS: WindowCalls = WindowCalls {
    enumerate: EnumWindows,
    visible: IsWindowVisible,
    window: GetWindow,
    window_pid: GetWindowThreadProcessId,
    current_pid: GetCurrentProcessId,
    iconic: IsIconic,
    zoomed: IsZoomed,
    show: ShowWindow,
    open_process: OpenProcess,
    process_image: QueryFullProcessImageNameW,
    close_process: CloseHandle,
};

pub(super) struct HiddenWindows<'a> {
    windows: Vec<(HWND, RestoreState)>,
    os: &'a WindowCalls,
}

struct Enumeration<'a> {
    hidden: HiddenWindows<'a>,
    main_exe: &'a Mutex<Option<String>>,
}

impl Drop for HiddenWindows<'_> {
    fn drop(&mut self) {
        // 仅统计窗口恢复阶段，不记录句柄、进程映像或用户路径。
        #[cfg(feature = "perf-tracing")]
        let _perf_guard = tracing::info_span!(
            target: "perf",
            "snap_restore_windows",
            window_count = self.windows.len()
        )
        .entered();
        for &(hwnd, state) in &self.windows {
            // SAFETY: HWND 来自本次枚举；命令仅恢复之前记录的窗口状态。
            unsafe { (self.os.show)(hwnd, restore_command(state)) };
        }
    }
}
unsafe extern "system" fn hide_own_window(hwnd: HWND, data: isize) -> i32 {
    // SAFETY: data 指向调用者栈上存活的枚举上下文；回调同步且独占。
    let state = unsafe { &mut *(data as *mut Enumeration<'_>) };
    let os = state.hidden.os;
    // SAFETY: HWND 来自本次枚举；仅查询窗口的当前可见性。
    if unsafe { (os.visible)(hwnd) } == 0 {
        return 1;
    }
    // SAFETY: HWND 在当前枚举回调期间有效，只读查询归属窗口。
    if !unsafe { (os.window)(hwnd, GW_OWNER) }.is_null() {
        return 1;
    }
    let mut pid = 0;
    // SAFETY: PID 输出在栈上独占可写；HWND 在同一回调中仍有效。
    unsafe { (os.window_pid)(hwnd, &raw mut pid) };
    // SAFETY: 只读取得当前进程的 PID，无参数。
    if pid == 0
        || (pid != unsafe { (os.current_pid)() } && !image_matches_process(os, pid, state.main_exe))
    {
        return 1;
    }
    // SAFETY: 同一个 HWND，判断隐藏前的窗口状态。
    let minimized = unsafe { (os.iconic)(hwnd) } != 0;
    // SAFETY: 仅在未最小化时查询当前 HWND 是否最大化。
    let placement = restore_state(minimized, || unsafe { (os.zoomed)(hwnd) } != 0);
    state.hidden.windows.push((hwnd, placement));
    // SAFETY: HWND 属于刚确认的本安装窗口；隐藏前的状态已记录。
    unsafe { (os.show)(hwnd, SW_HIDE) };
    1
}

fn image_matches_process(os: &WindowCalls, pid: u32, main: &Mutex<Option<String>>) -> bool {
    // SAFETY: 仅以有限查询权限打开已知 PID，不继承句柄。
    let process = unsafe { (os.open_process)(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return false;
    }
    let mut path = vec![0u16; 32_768];
    let mut count = 32_768u32;
    // SAFETY: process 未关闭，缓冲和容量均符合 Windows 的要求。
    let queried = unsafe { (os.process_image)(process, 0, path.as_mut_ptr(), &raw mut count) } != 0;
    // SAFETY: 配对关闭本次打开的进程句柄。
    unsafe { (os.close_process)(process) };
    // S9-11：只匹配完整映像路径，不隐藏同名的其他安装。
    queried && {
        let main = main
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        image_belongs_to_main(
            &String::from_utf16_lossy(&path[..count as usize]),
            main.as_deref(),
        )
    }
}
#[cfg_attr(
    feature = "perf-tracing",
    tracing::instrument(
        target = "perf",
        name = "snap_hide_windows",
        skip_all,
        fields(window_count = tracing::field::Empty)
    )
)]
pub(super) fn hide_application_windows() -> Result<HiddenWindows<'static>, String> {
    hide_windows_with(&WINDOWS, &MAIN_EXE_IMAGE)
}

fn hide_windows_with<'a>(
    os: &'a WindowCalls,
    main_exe: &'a Mutex<Option<String>>,
) -> Result<HiddenWindows<'a>, String> {
    let mut state = Enumeration {
        hidden: HiddenWindows {
            windows: Vec::new(),
            os,
        },
        main_exe,
    };
    // SAFETY: 回调同步运行，data 指向仍存活、独占可写的枚举上下文。
    if unsafe {
        (os.enumerate)(
            Some(hide_own_window),
            std::ptr::from_mut(&mut state) as isize,
        )
    } == 0
    {
        return Err(error("无法隐藏程序窗口"));
    }
    #[cfg(feature = "perf-tracing")]
    tracing::Span::current().record("window_count", state.hidden.windows.len());
    Ok(state.hidden)
}

#[cfg(test)]
mod tests {
    use super::{
        hide_windows_with, Mutex, WindowCalls, GW_OWNER, HANDLE, HWND,
        PROCESS_QUERY_LIMITED_INFORMATION, SHOW_WINDOW_CMD, SW_HIDE, SW_MAXIMIZE, SW_SHOW,
        SW_SHOWMINNOACTIVE, WNDENUMPROC,
    };
    use std::{cell::RefCell, ptr::null_mut};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Placement {
        Hidden,
        Normal,
        Maximized,
        Minimized,
    }

    #[derive(Clone, Copy)]
    struct Window {
        pid: u32,
        owned: bool,
        place: Placement,
        activated_by_restore: bool,
    }

    impl Window {
        const fn new(pid: u32, place: Placement) -> Self {
            Self {
                pid,
                place,
                owned: false,
                activated_by_restore: false,
            }
        }
    }

    const WORKER: u32 = 100;
    const MAIN: u32 = 101;
    const OTHER_INSTALL: u32 = 102;
    const OPEN_DENIED: u32 = 103;
    const IMAGE_UNREADABLE: u32 = 104;

    struct MemoryWindows {
        current: [Window; 9],
        fail_after: Option<usize>,
        process: Option<u32>,
        opened: Vec<u32>,
        closed: Vec<u32>,
    }

    impl MemoryWindows {
        fn new(fail_after: Option<usize>) -> Self {
            use Placement::{Hidden, Maximized, Minimized, Normal};
            Self {
                current: [
                    Window::new(WORKER, Minimized),
                    Window::new(MAIN, Maximized),
                    Window::new(OTHER_INSTALL, Normal),
                    Window {
                        owned: true,
                        ..Window::new(WORKER, Normal)
                    },
                    Window::new(MAIN, Normal),
                    Window::new(OPEN_DENIED, Normal),
                    Window::new(IMAGE_UNREADABLE, Normal),
                    Window::new(WORKER, Hidden),
                    Window::new(0, Normal),
                ],
                fail_after,
                process: None,
                opened: Vec::new(),
                closed: Vec::new(),
            }
        }
    }

    thread_local! {
        static TABLE: RefCell<MemoryWindows> = RefCell::new(MemoryWindows::new(None));
    }

    unsafe extern "system" fn enumerate(callback: WNDENUMPROC, data: isize) -> i32 {
        let Some(callback) = callback else {
            return 0;
        };
        let (count, fail_after) =
            TABLE.with_borrow(|table| (table.current.len(), table.fail_after));
        for n in 1..=count {
            if fail_after == Some(n - 1) {
                return 0;
            }
            // SAFETY: 按 Win32 同步回调约定传回调用方上下文；测试 HWND 是本表的标记。
            if unsafe { callback(n as HWND, data) } == 0 {
                return 0;
            }
        }
        1
    }

    fn information(hwnd: HWND) -> Option<Window> {
        let index = (hwnd as usize).checked_sub(1)?;
        TABLE.with_borrow(|table| table.current.get(index).copied())
    }

    unsafe extern "system" fn visible(hwnd: HWND) -> i32 {
        i32::from(information(hwnd).is_some_and(|window| window.place != Placement::Hidden))
    }

    unsafe extern "system" fn window(hwnd: HWND, relation: u32) -> HWND {
        if relation == GW_OWNER && information(hwnd).is_some_and(|window| window.owned) {
            1_usize as HWND
        } else {
            null_mut()
        }
    }

    unsafe extern "system" fn window_pid(hwnd: HWND, output: *mut u32) -> u32 {
        if let Some(window) = information(hwnd) {
            if !output.is_null() && window.pid != 0 {
                // SAFETY: 调用方提供独占可写的 PID 存储。
                unsafe { output.write(window.pid) };
                return 1;
            }
        }
        0
    }

    unsafe extern "system" fn current_pid() -> u32 {
        WORKER
    }

    unsafe extern "system" fn iconic(hwnd: HWND) -> i32 {
        i32::from(information(hwnd).is_some_and(|window| window.place == Placement::Minimized))
    }

    unsafe extern "system" fn zoomed(hwnd: HWND) -> i32 {
        i32::from(information(hwnd).is_some_and(|window| window.place == Placement::Maximized))
    }

    unsafe extern "system" fn show(hwnd: HWND, command: SHOW_WINDOW_CMD) -> i32 {
        TABLE.with_borrow_mut(|table| {
            let Some(window) = (hwnd as usize)
                .checked_sub(1)
                .and_then(|n| table.current.get_mut(n))
            else {
                return 0;
            };
            let was_visible = window.place != Placement::Hidden;
            window.place = match command {
                SW_HIDE => Placement::Hidden,
                SW_SHOW => Placement::Normal,
                SW_SHOWMINNOACTIVE => Placement::Minimized,
                SW_MAXIMIZE => Placement::Maximized,
                _ => return 0,
            };
            window.activated_by_restore = matches!(command, SW_SHOW | SW_MAXIMIZE);
            i32::from(was_visible)
        })
    }

    unsafe extern "system" fn open_process(access: u32, inherit: i32, pid: u32) -> HANDLE {
        TABLE.with_borrow_mut(|table| {
            if access != PROCESS_QUERY_LIMITED_INFORMATION
                || inherit != 0
                || table.process.is_some()
            {
                return null_mut();
            }
            if matches!(pid, MAIN | OTHER_INSTALL | IMAGE_UNREADABLE) {
                table.process = Some(pid);
                table.opened.push(pid);
                pid as HANDLE
            } else {
                null_mut()
            }
        })
    }

    unsafe extern "system" fn process_image(
        handle: HANDLE,
        flags: u32,
        path: *mut u16,
        count: *mut u32,
    ) -> i32 {
        let Ok(pid) = u32::try_from(handle as usize) else {
            return 0;
        };
        let image = match pid {
            MAIN => r"\\?\c:\TOOLBOX\main.exe",
            OTHER_INSTALL => r"D:\other\main.exe",
            _ => return 0,
        };
        if flags != 0
            || path.is_null()
            || count.is_null()
            || TABLE.with_borrow(|table| table.process != Some(pid))
        {
            return 0;
        }
        let mut len = 0_usize;
        // SAFETY: count 指向独占可写的 Win32 长度参数。
        let capacity = unsafe { *count } as usize;
        for word in image.encode_utf16() {
            if len + 1 >= capacity {
                return 0;
            }
            // SAFETY: 已按提供的容量校验，输出缓冲在查询期间由调用方独占。
            unsafe { path.add(len).write(word) };
            len += 1;
        }
        // SAFETY: 在上方保留了长度终止符的空间；count 容量内可表示长度。
        unsafe { path.add(len).write(0) };
        // SAFETY: count 指向独占可写的长度存储。
        unsafe { count.write(u32::try_from(len).unwrap_or(u32::MAX)) };
        1
    }

    unsafe extern "system" fn close_process(handle: HANDLE) -> i32 {
        TABLE.with_borrow_mut(|table| {
            let Ok(pid) = u32::try_from(handle as usize) else {
                return 0;
            };
            if table.process == Some(pid) {
                table.process = None;
                table.closed.push(pid);
                1
            } else {
                0
            }
        })
    }

    const MEMORY_WINDOWS: WindowCalls = WindowCalls {
        enumerate,
        visible,
        window,
        window_pid,
        current_pid,
        iconic,
        zoomed,
        show,
        open_process,
        process_image,
        close_process,
    };

    #[test]
    fn capture_hides_only_its_own_windows_and_releases_handles_even_if_enumeration_stops() {
        use Placement::{Hidden, Maximized, Minimized, Normal};
        let known_main = Mutex::new(Some(String::from(r"C:\toolbox\main.exe")));
        for fail_after in [None, Some(5)] {
            TABLE.set(MemoryWindows::new(fail_after));
            let hidden = hide_windows_with(&MEMORY_WINDOWS, &known_main);
            let placements = || TABLE.with_borrow(|table| table.current.map(|window| window.place));
            if fail_after.is_none() {
                assert_eq!(
                    placements(),
                    [Hidden, Hidden, Normal, Normal, Hidden, Normal, Normal, Hidden, Normal]
                );
                assert!(!TABLE.with_borrow(|table| table.current[3].activated_by_restore));
                drop(hidden.unwrap_or_else(|error| panic!("{error}")));
            } else {
                assert_eq!(hidden.err().as_deref(), Some("截图失败：无法隐藏程序窗口"));
            }
            assert_eq!(
                placements(),
                [Minimized, Maximized, Normal, Normal, Normal, Normal, Normal, Hidden, Normal]
            );
            TABLE.with_borrow(|table| {
                assert!(
                    !table.current[0].activated_by_restore,
                    "最小化的窗口不能由于截图而抢焦点"
                );
                assert_eq!(
                    table.opened,
                    if fail_after.is_none() {
                        &[MAIN, OTHER_INSTALL, MAIN, IMAGE_UNREADABLE][..]
                    } else {
                        &[MAIN, OTHER_INSTALL, MAIN][..]
                    }
                );
                assert_eq!(table.closed, table.opened);
                assert!(table.process.is_none());
            });
        }
    }
}
