//! CS-08/13/16：节点注册使用显示名，不能用它确认身份。
#[cfg(not(test))]
use windows_sys::Win32::System::{
    RemoteDesktop::{
        WTSFreeMemory, WTSQuerySessionInformationW, WTSUserName, WTS_CURRENT_SERVER_HANDLE,
        WTS_CURRENT_SESSION,
    },
    WindowsProgramming::GetUserNameW,
};

#[cfg(test)]
pub(super) fn current() -> String {
    // 单元测试不得读取真实登录名。
    "test-user".into()
}

#[cfg(not(test))]
pub(super) fn current() -> String {
    resolve_name(session_name, process_name)
}

pub(super) fn session_account() -> Option<String> {
    #[cfg(not(test))]
    {
        session_name()
    }
    #[cfg(test)]
    {
        None
    }
}

fn resolve_name(
    session: impl FnOnce() -> Option<String>,
    process: impl FnOnce() -> Option<String>,
) -> String {
    session().filter(|s| valid(s)).or_else(process).unwrap_or_default()
}

// 节点可以自行构造报文。限制为单行用户名，不传域名、UPN 或双向文本控制符。
pub(super) fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.encode_utf16().count() <= 256
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(c, '\\' | '/' | '@' | '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

#[cfg(test)]
mod tests;

#[cfg(not(test))]
fn session_name() -> Option<String> {
    // SAFETY: 仅查询当前会话，查询成功后由 WTSFreeMemory 释放返回的缓冲区。
    unsafe {
        session_string(
            |buffer, bytes| {
                WTSQuerySessionInformationW(
                    WTS_CURRENT_SERVER_HANDLE,
                    WTS_CURRENT_SESSION,
                    WTSUserName,
                    buffer,
                    bytes,
                )
            },
            |buffer| WTSFreeMemory(buffer.cast()),
        )
    }
}

// SAFETY: 成功时 query 必须给出有效的 UTF-16 缓冲区，free 必须能够释放该缓冲区。
unsafe fn session_string(
    query: impl FnOnce(&mut *mut u16, &mut u32) -> i32,
    free: impl FnOnce(*mut u16),
) -> Option<String> {
    let mut buffer = std::ptr::null_mut();
    let mut bytes = 0;
    let ok = query(&mut buffer, &mut bytes);
    if ok == 0 || buffer.is_null() {
        return None;
    }
    let name = if (2..=514).contains(&bytes) && bytes.is_multiple_of(2) {
        // SAFETY: 成功查询的有效缓冲区和字节数由调用方保证。
        let units = unsafe { std::slice::from_raw_parts(buffer, bytes as usize / 2) };
        String::from_utf16(units.strip_suffix(&[0]).unwrap_or(units)).ok()
    } else {
        None
    };
    free(buffer);
    name
}

#[cfg(not(test))]
fn process_name() -> Option<String> {
    process_string(|buffer, count| {
        // SAFETY: 输入长度等于可写 UTF-16 缓冲区容量，成功后长度包含结尾的 NUL。
        unsafe { GetUserNameW(buffer.as_mut_ptr(), count) }
    })
}

fn process_string(query: impl FnOnce(&mut [u16], &mut u32) -> i32) -> Option<String> {
    let mut buffer = [0_u16; 257];
    let mut count = 257;
    if query(&mut buffer, &mut count) == 0 {
        return None;
    }
    let units = buffer.get(..count as usize)?.strip_suffix(&[0])?;
    String::from_utf16(units).ok().filter(|s| valid(s))
}
