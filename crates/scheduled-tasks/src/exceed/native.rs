use super::Target;
use std::ptr::{from_mut, null_mut};
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HWND, POINT, RECT},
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

pub(super) fn locked() -> Option<bool> {
    let mut buf = null_mut();
    let mut size = 0;
    // SAFETY: current server/session, both output slots are writable.
    if unsafe {
        WTSQuerySessionInformationW(
            null_mut(),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &raw mut buf,
            &raw mut size,
        )
    } == 0
        || buf.is_null()
    {
        return None;
    }
    let data = if size as usize >= size_of::<WTSINFOEXW>() {
        // SAFETY: WTS returned the requested structure with sufficient length.
        let info = unsafe { buf.cast::<WTSINFOEXW>().read_unaligned() };
        if info.Level == 1 {
            // SAFETY: level 1 selects the level-1 union member, copied before freeing.
            Some(unsafe { info.Data.WTSInfoExLevel1 })
        } else {
            None
        }
    } else {
        None
    };
    // SAFETY: release exactly the buffer owned by this successful query.
    unsafe { WTSFreeMemory(buf.cast()) };
    let state = data.filter(|s| s.SessionState == WTSActive)?;
    match u32::try_from(state.SessionFlags).ok()? {
        WTS_SESSIONSTATE_LOCK => Some(true),
        WTS_SESSIONSTATE_UNLOCK => Some(false),
        _ => None,
    }
}

fn session_created(pid: u32, title: &str) -> Check<u64> {
    // SAFETY: OpenProcess validates the numeric PID. Query access only.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(INVALID);
    }
    let [mut birth, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: four distinct output slots and a live query handle.
    let ok = unsafe {
        GetProcessTimes(
            handle,
            &raw mut birth,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    let mut path = [0u16; 1024];
    let mut length = 1024;
    // SAFETY: the process handle is still open and length is the buffer capacity in UTF-16 units.
    let queried =
        unsafe { QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &raw mut length) };
    // SAFETY: this function owns the successful OpenProcess handle.
    unsafe { CloseHandle(handle) };
    if ok == 0 || queried == 0 {
        return Err(INVALID);
    }
    let image = String::from_utf16_lossy(&path[..length as usize]);
    if !super::matches_session(title, &image) {
        return Err("跳过：请选择 HDPClient.exe 的 Exceed 会话内的空白位置");
    }
    Ok((u64::from(birth.dwHighDateTime) << 32) | u64::from(birth.dwLowDateTime))
}

fn pid(window: HWND) -> Check<u32> {
    let mut id = 0;
    // SAFETY: user32 checks the opaque window handle, id is writable.
    if unsafe { GetWindowThreadProcessId(window, &raw mut id) } == 0
        || id == 0
        || id == std::process::id()
    {
        return Err(INVALID);
    }
    Ok(id)
}

fn inspect(window: HWND, x: i16, y: i16) -> Check<Target> {
    if window.is_null() {
        return Err(INVALID);
    }
    // SAFETY: user32 validates this opaque handle; null indicates failure.
    let root = unsafe { GetAncestor(window, GA_ROOT) };
    let owner = pid(window)?;
    if pid(root)? != owner {
        return Err(INVALID);
    }
    // SAFETY: these queries take opaque handles only, no application pointers.
    let visible = unsafe { IsWindowVisible(window) };
    // SAFETY: root is a user32 handle, including if destroyed during this check.
    let minimized = unsafe { IsIconic(root) };
    for handle in [root, window] {
        // SAFETY: user32 validates the opaque handle.
        if unsafe { IsWindowEnabled(handle) } == 0 {
            return Err(INVALID);
        }
    }
    if visible == 0 || minimized != 0 {
        return Err(INVALID);
    }
    let mut text = [0u16; 1024];
    // SAFETY: text has space for 1024 UTF-16 units including the terminator.
    let len = unsafe { GetWindowTextW(root, text.as_mut_ptr(), 1024) };
    if !(1..1023).contains(&len) {
        return Err(INVALID);
    }
    let title = String::from_utf16_lossy(&text[..usize::try_from(len).map_err(|_| INVALID)?]);
    let mut rect = RECT::default();
    // SAFETY: rect is a writable RECT, user32 validates the window.
    if unsafe { GetClientRect(window, from_mut(&mut rect)) } == 0 {
        return Err(INVALID);
    }
    let target = Target {
        window: window as usize,
        root: root as usize,
        pid: owner,
        created: session_created(owner, &title)?,
        title,
        width: rect.right,
        height: rect.bottom,
        x,
        y,
    };
    if !target.inside() {
        return Err("跳过：选点不在窗口客户区内");
    }
    Ok(target)
}

pub fn capture() -> Check<Target> {
    if locked() != Some(false) {
        return Err("无法确认桌面已解锁");
    }
    let mut point = POINT::default();
    // SAFETY: point is a writable POINT on the caller's desktop.
    if unsafe { GetCursorPos(&raw mut point) } == 0 {
        return Err(INVALID);
    }
    // SAFETY: point is passed by value, no input is generated.
    let window = unsafe { WindowFromPoint(point) };
    // SAFETY: point is writable, the system validates the non-null HWND.
    if window.is_null() || unsafe { ScreenToClient(window, &raw mut point) } == 0 {
        return Err(INVALID);
    }
    inspect(
        window,
        i16::try_from(point.x).map_err(|_| INVALID)?,
        i16::try_from(point.y).map_err(|_| INVALID)?,
    )
}

pub(super) fn validate(t: &Target) -> Check<()> {
    if inspect(t.window as HWND, t.x, t.y)? != *t {
        return Err(INVALID);
    }
    Ok(())
}

pub(super) fn click(t: &Target) -> &'static str {
    if let Err(reason) = validate(t) {
        return reason;
    }
    if locked() != Some(true) {
        return "跳过：未确认仍在锁屏";
    }
    let hwnd = t.window as HWND;
    let pos = (isize::from(t.y) << 16) | isize::from(t.x);
    // SAFETY: a validated non-null HWND and scalar client coordinates only.
    if unsafe { PostMessageW(hwnd, WM_LBUTTONDOWN, 1, pos) } == 0 {
        return "失败：未能投递按下消息";
    }
    // SAFETY: pair the down with one release to the same window, no pointers.
    if unsafe { PostMessageW(hwnd, WM_LBUTTONUP, 0, pos) } == 0 {
        return "失败：按下已投递，松开未投递，请检查鼠标状态";
    }
    "本地已投递，远程效果未知"
}
