use super::Target;
use std::ptr::{from_mut, null_mut};
use windows_sys::Win32::{
    Foundation::{FILETIME, POINT, RECT},
    Graphics::Gdi::ScreenToClient,
    System::{
        RemoteDesktop::{
            WTSActive, WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
            WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
        },
        Threading::{
            GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
    UI::Input::KeyboardAndMouse::IsWindowEnabled,
    UI::WindowsAndMessaging::{
        GetAncestor, GetClientRect, GetCursorPos, GetWindowTextW, GetWindowThreadProcessId,
        IsIconic, IsWindowVisible, PostMessageW, WindowFromPoint, GA_ROOT, WM_LBUTTONDOWN,
        WM_LBUTTONUP,
    },
};

type Check<T> = Result<T, &'static str>;
const INVALID: &str = "跳过：原 Exceed 窗口不可用或已变化";

trait Desktop {
    fn session(&self) -> Option<(bool, i32)>;
    fn parent(&self, window: usize) -> usize;
    fn owner(&self, window: usize) -> Option<u32>;
    fn visibility(&self, root: usize, window: usize) -> (bool, bool);
    fn enabled(&self, window: usize) -> bool;
    fn title(&self, root: usize, text: &mut [u16; 1024]) -> i32;
    fn dimensions(&self, window: usize) -> Option<(i32, i32)>;
    fn image(&self, pid: u32, path: &mut [u16; 1024]) -> Option<(FILETIME, u32)>;
    fn point(&self) -> Option<(usize, POINT)>;
    fn post(&self, window: usize, event: u32, buttons: usize, pos: isize) -> bool;
}

struct Windows;

impl Desktop for Windows {
    fn session(&self) -> Option<(bool, i32)> {
        // SAFETY: successful WTS query owns a buffer of `size` bytes, released by WTSFreeMemory.
        unsafe { session_info(query_session, free_session) }
    }

    fn parent(&self, window: usize) -> usize {
        // SAFETY: user32 validates the opaque handle.
        unsafe { GetAncestor(window as _, GA_ROOT) as usize }
    }

    fn owner(&self, window: usize) -> Option<u32> {
        owner_from(|pid| {
            // SAFETY: user32 validates the opaque handle and pid is writable.
            unsafe { GetWindowThreadProcessId(window as _, pid) }
        })
    }

    fn visibility(&self, root: usize, window: usize) -> (bool, bool) {
        // SAFETY: user32 validates the opaque handle.
        let visible = unsafe { IsWindowVisible(window as _) } != 0;
        // SAFETY: user32 validates the opaque handle.
        let minimized = unsafe { IsIconic(root as _) } != 0;
        (visible, minimized)
    }

    fn enabled(&self, window: usize) -> bool {
        // SAFETY: user32 validates the opaque handle.
        (unsafe { IsWindowEnabled(window as _) }) != 0
    }

    fn title(&self, root: usize, text: &mut [u16; 1024]) -> i32 {
        // SAFETY: text has space for 1024 UTF-16 units including the terminator.
        unsafe { GetWindowTextW(root as _, text.as_mut_ptr(), 1024) }
    }

    fn dimensions(&self, window: usize) -> Option<(i32, i32)> {
        dimensions_from(|rect| {
            // SAFETY: rect is writable and user32 validates the window.
            (unsafe { GetClientRect(window as _, from_mut(rect)) }) != 0
        })
    }

    fn image(&self, pid: u32, path: &mut [u16; 1024]) -> Option<(FILETIME, u32)> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        query_image(
            pid,
            path,
            |id| {
                // SAFETY: OpenProcess validates the numeric PID. Query access only.
                let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id) };
                if handle.is_null() {
                    return None;
                }
                // SAFETY: ownership of the successful OpenProcess result is transferred once.
                Some(unsafe { OwnedHandle::from_raw_handle(handle.cast()) })
            },
            |process, [birth, exit, kernel, user]| {
                // SAFETY: distinct output slots and a live query handle.
                (unsafe {
                    GetProcessTimes(process.as_raw_handle().cast(), birth, exit, kernel, user)
                }) != 0
            },
            |process, path, len| {
                // SAFETY: process owns a live handle and len initially describes path's capacity.
                (unsafe {
                    QueryFullProcessImageNameW(
                        process.as_raw_handle().cast(),
                        0,
                        path.as_mut_ptr(),
                        len,
                    )
                }) != 0
            },
        )
    }

    fn point(&self) -> Option<(usize, POINT)> {
        client_point(
            // SAFETY: point is writable on the caller's desktop.
            |point| (unsafe { GetCursorPos(point) }) != 0,
            // SAFETY: point is passed by value, no input is generated.
            |point| unsafe { WindowFromPoint(point) as usize },
            // SAFETY: point is writable; the system validates the non-null HWND.
            |window, point| (unsafe { ScreenToClient(window as _, point) }) != 0,
        )
    }

    fn post(&self, window: usize, event: u32, buttons: usize, pos: isize) -> bool {
        // SAFETY: a validated non-null HWND and scalar arguments, no pointers.
        (unsafe { PostMessageW(window as _, event, buttons, pos) }) != 0
    }
}

fn owner_from(thread: impl FnOnce(&mut u32) -> u32) -> Option<u32> {
    let mut pid = 0;
    (thread(&mut pid) != 0).then_some(pid)
}

fn dimensions_from(client_rect: impl FnOnce(&mut RECT) -> bool) -> Option<(i32, i32)> {
    let mut rect = RECT::default();
    client_rect(&mut rect).then_some((rect.right, rect.bottom))
}

fn query_session(buffer: &mut *mut u16, size: &mut u32) -> bool {
    // SAFETY: current server/session, both output slots are writable.
    (unsafe {
        WTSQuerySessionInformationW(
            null_mut(),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            buffer,
            size,
        )
    }) != 0
}

fn free_session(buffer: *mut u16) {
    // SAFETY: session_info passes only a non-null successful WTS query allocation.
    unsafe { WTSFreeMemory(buffer.cast()) };
}

// SAFETY contract: query must return a buffer of at least the returned length (or null)
// on success, and release must free that same allocation.
unsafe fn session_info(
    query: impl FnOnce(&mut *mut u16, &mut u32) -> bool,
    release: impl FnOnce(*mut u16),
) -> Option<(bool, i32)> {
    let mut buffer = null_mut();
    let mut size = 0;
    if !query(&mut buffer, &mut size) || buffer.is_null() {
        return None;
    }
    let info = if (size as usize) >= size_of::<WTSINFOEXW>() {
        // SAFETY: the query returned at least a full info structure; no alignment requirement.
        Some(unsafe { buffer.cast::<WTSINFOEXW>().read_unaligned() })
    } else {
        None
    };
    release(buffer);
    let info = info.filter(|info| info.Level == 1)?;
    // SAFETY: Level 1 selects this union member; the structure was copied before release.
    let state = unsafe { info.Data.WTSInfoExLevel1 };
    Some((state.SessionState == WTSActive, state.SessionFlags))
}

fn query_image<P>(
    pid: u32,
    path: &mut [u16; 1024],
    open: impl FnOnce(u32) -> Option<P>,
    times: impl FnOnce(&P, &mut [FILETIME; 4]) -> bool,
    name: impl FnOnce(&P, &mut [u16; 1024], &mut u32) -> bool,
) -> Option<(FILETIME, u32)> {
    let process = open(pid)?;
    let mut timestamps = [FILETIME::default(); 4];
    let timed = times(&process, &mut timestamps);
    let mut length = 1024;
    let named = name(&process, path, &mut length);
    (timed && named).then_some((timestamps[0], length))
}

fn client_point(
    screen: impl FnOnce(&mut POINT) -> bool,
    at: impl FnOnce(POINT) -> usize,
    translate: impl FnOnce(usize, &mut POINT) -> bool,
) -> Option<(usize, POINT)> {
    let mut point = POINT::default();
    if !screen(&mut point) {
        return None;
    }
    let window = at(point);
    if window == 0 || !translate(window, &mut point) {
        return None;
    }
    Some((window, point))
}

pub(super) fn locked() -> Option<bool> {
    lock_state(&Windows)
}

fn lock_state(desktop: &impl Desktop) -> Option<bool> {
    let (_, flags) = desktop.session().filter(|(active, _)| *active)?;
    match u32::try_from(flags).ok()? {
        WTS_SESSIONSTATE_LOCK => Some(true),
        WTS_SESSIONSTATE_UNLOCK => Some(false),
        _ => None,
    }
}

fn session_created(desktop: &impl Desktop, pid: u32, title: &str) -> Check<u64> {
    let mut path = [0u16; 1024];
    let (birth, len) = desktop.image(pid, &mut path).ok_or(INVALID)?;
    let image = String::from_utf16_lossy(&path[..len as usize]);
    if !super::matches_session(title, &image) {
        return Err("跳过：请选择 HDPClient.exe 的 Exceed 会话内的空白位置");
    }
    Ok((u64::from(birth.dwHighDateTime) << 32) | u64::from(birth.dwLowDateTime))
}

fn pid(desktop: &impl Desktop, window: usize) -> Check<u32> {
    desktop
        .owner(window)
        .filter(|id| *id != 0 && *id != std::process::id())
        .ok_or(INVALID)
}

fn inspect(desktop: &impl Desktop, window: usize, x: i16, y: i16) -> Check<Target> {
    if window == 0 {
        return Err(INVALID);
    }
    let root = desktop.parent(window);
    let owner = pid(desktop, window)?;
    if pid(desktop, root)? != owner {
        return Err(INVALID);
    }
    let (visible, minimized) = desktop.visibility(root, window);
    for handle in [root, window] {
        if !desktop.enabled(handle) {
            return Err(INVALID);
        }
    }
    if !visible || minimized {
        return Err(INVALID);
    }
    let mut text = [0_u16; 1024];
    let len = desktop.title(root, &mut text);
    if !(1..1023).contains(&len) {
        return Err(INVALID);
    }
    let title = String::from_utf16_lossy(&text[..usize::try_from(len).map_err(|_| INVALID)?]);
    let (width, height) = desktop.dimensions(window).ok_or(INVALID)?;
    let target = Target {
        window,
        root,
        pid: owner,
        created: session_created(desktop, owner, &title)?,
        title,
        width,
        height,
        x,
        y,
    };
    if !target.inside() {
        return Err("跳过：选点不在窗口客户区内");
    }
    Ok(target)
}

pub fn capture() -> Check<Target> {
    capture_with(&Windows)
}

fn capture_with(desktop: &impl Desktop) -> Check<Target> {
    if lock_state(desktop) != Some(false) {
        return Err("无法确认桌面已解锁");
    }
    let (window, point) = desktop.point().ok_or(INVALID)?;
    inspect(
        desktop,
        window,
        i16::try_from(point.x).map_err(|_| INVALID)?,
        i16::try_from(point.y).map_err(|_| INVALID)?,
    )
}

pub(super) fn validate(t: &Target) -> Check<()> {
    validate_with(&Windows, t)
}

fn validate_with(desktop: &impl Desktop, t: &Target) -> Check<()> {
    if inspect(desktop, t.window, t.x, t.y)? != *t {
        return Err(INVALID);
    }
    Ok(())
}

pub(super) fn click(t: &Target) -> &'static str {
    click_with(&Windows, t)
}

fn click_with(desktop: &impl Desktop, t: &Target) -> &'static str {
    if let Err(reason) = validate_with(desktop, t) {
        return reason;
    }
    if lock_state(desktop) != Some(true) {
        return "跳过：未确认仍在锁屏";
    }
    let pos = (isize::from(t.y) << 16) | isize::from(t.x);
    if !desktop.post(t.window, WM_LBUTTONDOWN, 1, pos) {
        return "失败：未能投递按下消息";
    }
    if !desktop.post(t.window, WM_LBUTTONUP, 0, pos) {
        return "失败：按下已投递，松开未投递，请检查鼠标状态";
    }
    "本地已投递，远程效果未知"
}

#[cfg(test)]
mod tests;
