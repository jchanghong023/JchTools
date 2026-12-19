//! CS-08/13/16：节点注册使用显示名，不能用它确认身份。
use windows_sys::Win32::System::{
    RemoteDesktop::{
        WTSFreeMemory, WTSQuerySessionInformationW, WTSUserName, WTS_CURRENT_SERVER_HANDLE,
        WTS_CURRENT_SESSION, WTS_INFO_CLASS,
    },
    WindowsProgramming::GetUserNameW,
};

pub(super) fn current() -> String {
    session_name().or_else(process_name).unwrap_or_default()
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

fn session_name() -> Option<String> {
    session_string(WTSUserName).filter(|name| valid(name))
}

fn session_string(field: WTS_INFO_CLASS) -> Option<String> {
    let mut buffer = std::ptr::null_mut();
    let mut bytes = 0;
    // SAFETY: 仅查询当前会话，两个输出参数分别指向有效的指针和字节数。
    let ok = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            field,
            &raw mut buffer,
            &raw mut bytes,
        )
    };
    if ok == 0 || buffer.is_null() {
        return None;
    }
    let name = if (2..=514).contains(&bytes) && bytes.is_multiple_of(2) {
        // SAFETY: 调用方只查询用户名或域名，均为 UTF-16；长度由系统给出。
        let units = unsafe { std::slice::from_raw_parts(buffer, bytes as usize / 2) };
        String::from_utf16(units.strip_suffix(&[0]).unwrap_or(units)).ok()
    } else {
        None
    };
    // SAFETY: WTS 分配的非空缓冲区只释放一次，name 已拥有独立存储。
    unsafe { WTSFreeMemory(buffer.cast()) };
    name
}

#[cfg(all(test, feature = "realtest"))]
pub(super) fn company_account() -> Option<String> {
    use windows_sys::Win32::Security::Authentication::Identity::{
        GetUserNameExW, NameSamCompatible, NameUserPrincipal, EXTENDED_NAME_FORMAT,
    };
    use windows_sys::Win32::System::RemoteDesktop::WTSDomainName;

    fn principal(format: EXTENDED_NAME_FORMAT) -> Option<String> {
        let mut buffer = [0_u16; 514];
        let mut len = buffer.len() as u32;
        // SAFETY: buffer 可写，len 是缓冲区的 UTF-16 容量，成功时不含末尾 NUL。
        if unsafe { GetUserNameExW(format, buffer.as_mut_ptr(), &raw mut len) } == 0 {
            return None;
        }
        String::from_utf16(buffer.get(..len as usize)?).ok()
    }

    let account = session_name()?;
    if account.len() > 128 || !super::allowlist::valid(&account) {
        return None;
    }
    let session_domain = session_string(WTSDomainName)?;
    let sam = principal(NameSamCompatible)?;
    let (domain, sam_account) = sam.split_once('\\')?;
    if session_domain.is_empty()
        || !domain.eq_ignore_ascii_case(&session_domain)
        || !sam_account.eq_ignore_ascii_case(&account)
    {
        return None;
    }

    // 只接受共享中心所属公司的域登录，且不从不同的 UPN 别名推测账号。
    let upn = principal(NameUserPrincipal)?;
    let (upn_account, realm) = upn.split_once('@')?;
    (realm.eq_ignore_ascii_case("huawei.com") && upn_account.eq_ignore_ascii_case(&account))
        .then_some(account)
}

fn process_name() -> Option<String> {
    let mut buffer = [0_u16; 257];
    let mut count = 257;
    // SAFETY: 输入长度等于可写 UTF-16 缓冲区容量，成功后长度包含结尾的 NUL。
    if unsafe { GetUserNameW(buffer.as_mut_ptr(), &raw mut count) } == 0 {
        return None;
    }
    let units = buffer.get(..count as usize)?.strip_suffix(&[0])?;
    String::from_utf16(units).ok().filter(|s| valid(s))
}
