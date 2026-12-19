//! Windows 用户会话身份：所有管道与单实例键共享当前进程主令牌，不读取环境变量。
use std::sync::LazyLock;

#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL},
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenSessionId, TokenUser,
        PSID, SECURITY_MAX_SID_SIZE, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

static KEY: LazyLock<Result<String, String>> = LazyLock::new(query_user_session_key);

/// 返回进程生命周期内缓存的用户 SID 与令牌会话 ID；查询失败不得生成替代身份。
pub fn user_session_key() -> Result<&'static str, String> {
    cached_key(&KEY)
}

fn cached_key(
    cache: &LazyLock<Result<String, String>, impl FnOnce() -> Result<String, String>>,
) -> Result<&str, String> {
    LazyLock::force(cache).as_deref().map_err(Clone::clone)
}

#[cfg(not(windows))]
fn query_user_session_key() -> Result<String, String> {
    Err("当前平台不支持 Windows 用户会话身份查询".into())
}

#[cfg(windows)]
fn query_user_session_key() -> Result<String, String> {
    WINDOWS.current_key()
}

#[cfg(windows)]
pub fn same_user_session(process: &std::os::windows::io::OwnedHandle) -> Result<bool, String> {
    use std::os::windows::io::AsRawHandle;
    WINDOWS.same_user_session(process.as_raw_handle(), &KEY)
}

#[cfg(windows)]
pub(crate) fn process_key(process: HANDLE) -> Result<String, String> {
    WINDOWS.process_key(process)
}

#[cfg(windows)]
struct TokenApi {
    current_process: unsafe extern "system" fn() -> HANDLE,
    open: unsafe extern "system" fn(HANDLE, u32, *mut HANDLE) -> i32,
    information: unsafe extern "system" fn(
        HANDLE,
        TOKEN_INFORMATION_CLASS,
        *mut c_void,
        u32,
        *mut u32,
    ) -> i32,
    sid_text: unsafe extern "system" fn(PSID, *mut *mut u16) -> i32,
    close: unsafe extern "system" fn(HANDLE) -> i32,
    free: unsafe extern "system" fn(HLOCAL) -> HLOCAL,
    last_error: fn() -> std::io::Error,
}

#[cfg(windows)]
const WINDOWS: TokenApi = TokenApi {
    current_process: GetCurrentProcess,
    open: OpenProcessToken,
    information: GetTokenInformation,
    sid_text: ConvertSidToStringSidW,
    close: CloseHandle,
    free: LocalFree,
    last_error: std::io::Error::last_os_error,
};

#[cfg(windows)]
impl TokenApi {
    fn current_key(&self) -> Result<String, String> {
        // SAFETY: 当前进程伪句柄不转交所有权。
        self.process_key(unsafe { (self.current_process)() })
    }

    fn same_user_session(
        &self,
        process: HANDLE,
        current: &LazyLock<Result<String, String>, impl FnOnce() -> Result<String, String>>,
    ) -> Result<bool, String> {
        Ok(self.process_key(process)? == cached_key(current)?)
    }

    fn failure(&self, stage: &str) -> String {
        format!("{stage}：{}", (self.last_error)())
    }

    fn process_key(&self, process: HANDLE) -> Result<String, String> {
        struct Token<'a>(HANDLE, &'a TokenApi);
        impl Drop for Token<'_> {
            fn drop(&mut self) {
                // SAFETY: 本结构独占成功打开的令牌句柄。
                unsafe { (self.1.close)(self.0) };
            }
        }
        struct SidText<'a>(*mut u16, &'a TokenApi);
        impl Drop for SidText<'_> {
            fn drop(&mut self) {
                // SAFETY: 转换 API 的 LocalAlloc 结果由本结构唯一释放。
                unsafe { (self.1.free)(self.0.cast()) };
            }
        }

        let mut raw_token = std::ptr::null_mut();
        // SAFETY: 调用方在查询期间持有进程句柄，输出指针可写；只查询进程主令牌。
        if unsafe { (self.open)(process, TOKEN_QUERY, &raw mut raw_token) } == 0 {
            return Err(self.failure("读取 Windows 进程主令牌失败"));
        }
        let token = Token(raw_token, self);
        // TOKEN_USER 与最大合法 SID 的固定栈空间，usize 对齐满足 TOKEN_USER 指针要求。
        const WORDS: usize = (std::mem::size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize)
            .div_ceil(std::mem::size_of::<usize>());
        let mut storage = [0_usize; WORDS];
        let buffer_size = u32::try_from(std::mem::size_of_val(&storage))
            .map_err(|_| "Windows 用户令牌缓冲区过大".to_string())?;
        let mut returned = 0;
        // SAFETY: token 有效，storage 正确对齐且容量为 buffer_size 字节。
        if unsafe {
            (self.information)(
                token.0,
                TokenUser,
                storage.as_mut_ptr().cast(),
                buffer_size,
                &raw mut returned,
            )
        } == 0
        {
            return Err(self.failure("读取 Windows 用户 SID 失败"));
        }
        if (returned as usize) < std::mem::size_of::<TOKEN_USER>() || returned > buffer_size {
            return Err("Windows 用户令牌长度无效".into());
        }
        // SAFETY: TokenUser 成功返回的结构及其 SID 都属于仍存活的 storage。
        let user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
        let mut sid = std::ptr::null_mut();
        // SAFETY: 用户 SID 来自内核，输出为转换 API 分配的零终止字符串。
        if unsafe { (self.sid_text)(user.User.Sid, &raw mut sid) } == 0 {
            return Err(self.failure("编码 Windows 用户 SID 失败"));
        }
        let sid = SidText(sid, self);
        let mut length = 0;
        // SAFETY: 转换成功保证 UTF-16 字符串以零终止，sid 持有分配直到读取结束。
        while unsafe { *sid.0.wrapping_add(length) } != 0 {
            length += 1;
        }
        // SAFETY: 前述扫描确定字符串范围，分配仍存活。
        let text = unsafe { std::slice::from_raw_parts(sid.0, length) };
        // 系统 SID 文本仅含 ASCII；一次分配同时预留会话后缀，不复制中间字符串。
        let mut key = String::with_capacity(length + 19);
        for value in text {
            let character = char::from_u32(u32::from(*value)).ok_or("Windows 用户 SID 编码无效")?;
            key.push(character);
        }
        let mut session = 0_u32;
        let session_size = u32::try_from(std::mem::size_of_val(&session))
            .map_err(|_| "Windows 会话缓冲区过大".to_string())?;
        // SAFETY: 使用同一主令牌，session 是正确大小且对齐的可写 DWORD。
        if unsafe {
            (self.information)(
                token.0,
                TokenSessionId,
                (&raw mut session).cast(),
                session_size,
                &raw mut returned,
            )
        } == 0
        {
            return Err(self.failure("读取 Windows 令牌会话失败"));
        }
        if returned != session_size {
            return Err("Windows 令牌会话长度无效".into());
        }
        use std::fmt::Write;
        write!(key, "-session-{session}").map_err(|_| "编码 Windows 会话身份失败")?;
        Ok(key)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{cell::RefCell, mem::size_of, ptr};
    use windows_sys::Win32::Security::SID_AND_ATTRIBUTES;

    const CURRENT: usize = 1;
    const PEER: usize = 2;
    const TOKEN_BASE: usize = 10;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Fault {
        None,
        Open,
        User,
        UserLength(u32),
        ConvertSid,
        SidEncoding,
        Session,
        SessionLength(u32),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Release {
        Sid,
        WrongSid,
        Token(usize),
    }

    #[derive(Clone, Copy)]
    struct Identity {
        sid: &'static str,
        session: u32,
    }

    const IDENTITY: Identity = Identity {
        sid: "S-1-5-21-17",
        session: 42,
    };

    struct Fixture {
        identities: [Identity; 2],
        fault: Fault,
        open_attempts: usize,
        sid: Option<Box<[u16]>>,
        releases: Vec<Release>,
    }

    impl Default for Fixture {
        fn default() -> Self {
            Self {
                identities: [IDENTITY; 2],
                fault: Fault::None,
                open_attempts: 0,
                sid: None,
                releases: Vec::new(),
            }
        }
    }

    thread_local! {
        static FIXTURE: RefCell<Fixture> = RefCell::new(Fixture::default());
    }

    const FAKE: TokenApi = TokenApi {
        current_process,
        open,
        information,
        sid_text,
        close,
        free,
        last_error: || std::io::Error::other("fixture access denied"),
    };

    unsafe extern "system" fn current_process() -> HANDLE {
        CURRENT as HANDLE
    }

    unsafe extern "system" fn open(process: HANDLE, access: u32, token: *mut HANDLE) -> i32 {
        FIXTURE.with_borrow_mut(|fixture| {
            fixture.open_attempts += 1;
            let process = process as usize;
            if fixture.fault == Fault::Open
                || !matches!(process, CURRENT | PEER)
                || access != TOKEN_QUERY
            {
                return 0;
            }
            unsafe { token.write((TOKEN_BASE + process) as HANDLE) };
            1
        })
    }

    unsafe extern "system" fn information(
        token: HANDLE,
        class: TOKEN_INFORMATION_CLASS,
        buffer: *mut c_void,
        capacity: u32,
        length: *mut u32,
    ) -> i32 {
        FIXTURE.with_borrow(|fixture| {
            let process = (token as usize).wrapping_sub(TOKEN_BASE);
            if !matches!(process, CURRENT | PEER) {
                return 0;
            }
            if class == TokenUser && fixture.fault != Fault::User {
                let size = size_of::<TOKEN_USER>() + 1;
                if (capacity as usize) < size {
                    return 0;
                }
                // Keep the synthetic SID marker in the caller's token-information buffer.
                let sid = buffer.cast::<u8>().wrapping_add(size_of::<TOKEN_USER>());
                let user = TOKEN_USER {
                    User: SID_AND_ATTRIBUTES {
                        Sid: sid.cast(),
                        Attributes: 0,
                    },
                };
                let reported = match fixture.fault {
                    Fault::UserLength(length) => length,
                    _ => size as u32,
                };
                unsafe {
                    sid.write(process as u8);
                    buffer.cast::<TOKEN_USER>().write(user);
                    length.write(reported);
                }
                return 1;
            }
            if class == TokenSessionId
                && fixture.fault != Fault::Session
                && capacity as usize == size_of::<u32>()
            {
                let reported = match fixture.fault {
                    Fault::SessionLength(length) => length,
                    _ => size_of::<u32>() as u32,
                };
                unsafe {
                    buffer
                        .cast::<u32>()
                        .write(fixture.identities[process - 1].session);
                    length.write(reported);
                }
                return 1;
            }
            0
        })
    }

    unsafe extern "system" fn sid_text(sid: PSID, output: *mut *mut u16) -> i32 {
        FIXTURE.with_borrow_mut(|fixture| {
            if sid.is_null() || fixture.fault == Fault::ConvertSid {
                return 0;
            }
            let process = unsafe { sid.cast::<u8>().read() } as usize;
            if !matches!(process, CURRENT | PEER) {
                return 0;
            }
            let text = if fixture.fault == Fault::SidEncoding {
                vec![0xd800, 0].into_boxed_slice()
            } else {
                fixture.identities[process - 1]
                    .sid
                    .encode_utf16()
                    .chain([0])
                    .collect()
            };
            let text = fixture.sid.insert(text);
            unsafe { output.write(text.as_mut_ptr()) };
            1
        })
    }

    unsafe extern "system" fn close(token: HANDLE) -> i32 {
        FIXTURE.with_borrow_mut(|fixture| fixture.releases.push(Release::Token(token as usize)));
        1
    }

    unsafe extern "system" fn free(sid: HLOCAL) -> HLOCAL {
        FIXTURE.with_borrow_mut(|fixture| {
            if let Some(text) = &mut fixture.sid {
                if text.as_mut_ptr().cast() == sid {
                    fixture.sid = None;
                    fixture.releases.push(Release::Sid);
                    return ptr::null_mut();
                }
            }
            fixture.releases.push(Release::WrongSid);
            sid
        })
    }

    fn reset(fault: Fault) {
        FIXTURE.with_borrow_mut(|fixture| {
            *fixture = Fixture {
                fault,
                ..Fixture::default()
            };
        });
    }

    fn assert_releases(expected: &[Release]) {
        FIXTURE.with_borrow(|fixture| {
            assert_eq!(fixture.releases, expected);
            assert!(fixture.sid.is_none());
        });
    }

    #[test]
    fn process_key_uses_the_sid_and_the_session_and_releases_both_resources() {
        reset(Fault::None);
        assert_eq!(
            FAKE.process_key(PEER as HANDLE).unwrap(),
            "S-1-5-21-17-session-42"
        );
        assert_releases(&[Release::Sid, Release::Token(TOKEN_BASE + PEER)]);
    }

    #[test]
    fn rejects_api_failures_invalid_lengths_and_invalid_sid_without_leaking() {
        const TOKEN: &[Release] = &[Release::Token(TOKEN_BASE + PEER)];
        const BOTH: &[Release] = &[Release::Sid, Release::Token(TOKEN_BASE + PEER)];
        for (fault, message, released) in [
            (
                Fault::Open,
                "读取 Windows 进程主令牌失败：fixture access denied",
                &[][..],
            ),
            (
                Fault::User,
                "读取 Windows 用户 SID 失败：fixture access denied",
                TOKEN,
            ),
            (
                Fault::UserLength(size_of::<TOKEN_USER>() as u32 - 1),
                "Windows 用户令牌长度无效",
                TOKEN,
            ),
            (
                Fault::UserLength(u32::MAX),
                "Windows 用户令牌长度无效",
                TOKEN,
            ),
            (
                Fault::ConvertSid,
                "编码 Windows 用户 SID 失败：fixture access denied",
                TOKEN,
            ),
            (Fault::SidEncoding, "Windows 用户 SID 编码无效", BOTH),
            (
                Fault::Session,
                "读取 Windows 令牌会话失败：fixture access denied",
                BOTH,
            ),
            (
                Fault::SessionLength(size_of::<u32>() as u32 - 1),
                "Windows 令牌会话长度无效",
                BOTH,
            ),
            (
                Fault::SessionLength(size_of::<u32>() as u32 + 1),
                "Windows 令牌会话长度无效",
                BOTH,
            ),
        ] {
            reset(fault);
            assert_eq!(
                FAKE.process_key(PEER as HANDLE).unwrap_err(),
                message,
                "{fault:?}"
            );
            assert_releases(released);
        }

        reset(Fault::None);
        assert_eq!(
            FAKE.process_key(ptr::null_mut()).unwrap_err(),
            "读取 Windows 进程主令牌失败：fixture access denied"
        );
        assert_releases(&[]);
    }

    #[test]
    fn matching_requires_both_sid_and_session() {
        reset(Fault::None);
        let current = LazyLock::new(|| FAKE.current_key());
        assert!(FAKE.same_user_session(PEER as HANDLE, &current).unwrap());

        FIXTURE.with_borrow_mut(|fixture| fixture.identities[PEER - 1].session += 1);
        assert!(!FAKE.same_user_session(PEER as HANDLE, &current).unwrap());

        FIXTURE.with_borrow_mut(|fixture| {
            fixture.identities[PEER - 1] = Identity {
                sid: "S-1-5-21-18",
                ..IDENTITY
            };
        });
        assert!(!FAKE.same_user_session(PEER as HANDLE, &current).unwrap());

        assert_eq!(
            FAKE.same_user_session(ptr::null_mut(), &current)
                .unwrap_err(),
            "读取 Windows 进程主令牌失败：fixture access denied"
        );
    }

    #[test]
    fn current_key_caches_successes_and_failures_without_retrying() {
        reset(Fault::None);
        let current = LazyLock::new(|| FAKE.current_key());
        let first = cached_key(&current).unwrap();
        assert_eq!(first, "S-1-5-21-17-session-42");
        FIXTURE.with_borrow_mut(|fixture| fixture.identities[CURRENT - 1].session += 1);
        assert!(ptr::eq(first, cached_key(&current).unwrap()));
        FIXTURE.with_borrow(|fixture| assert_eq!(fixture.open_attempts, 1));
        assert_releases(&[Release::Sid, Release::Token(TOKEN_BASE + CURRENT)]);

        reset(Fault::Open);
        let current = LazyLock::new(|| FAKE.current_key());
        let error = cached_key(&current).unwrap_err();
        assert_eq!(error, "读取 Windows 进程主令牌失败：fixture access denied");
        FIXTURE.with_borrow_mut(|fixture| fixture.fault = Fault::None);
        assert_eq!(error, cached_key(&current).unwrap_err());
        FIXTURE.with_borrow(|fixture| assert_eq!(fixture.open_attempts, 1));
        assert_releases(&[]);
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    #[test]
    fn query_user_session_key_is_unavailable_off_windows() {
        assert!(super::query_user_session_key().is_err());
        assert!(super::user_session_key().is_err());
    }
}
