//! Windows 原生凭据保护、同步 WinHTTP 和通知。每个会话独占句柄，Cookie 由上层统一管理。
use crate::api::{Error, Reply, Response, Transport};
#[cfg(not(test))]
use std::thread::sleep as notification_pause;
use std::{
    ffi::c_void,
    ptr::{null, null_mut},
};
#[cfg(not(test))]
use windows_sys::Win32::{
    Foundation::{GetLastError, LocalFree},
    Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
        WinHttpQueryOption, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
        WinHttpSetOption, WinHttpSetTimeouts,
    },
    Security::Cryptography::{CryptProtectData, CryptUnprotectData},
    UI::{
        Shell::Shell_NotifyIconW,
        WindowsAndMessaging::{CreateWindowExW, DestroyWindow, LoadIconW},
    },
};
use windows_sys::Win32::{
    Networking::WinHttp::{
        ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED, ERROR_WINHTTP_SECURE_CERT_CN_INVALID,
        ERROR_WINHTTP_SECURE_CERT_DATE_INVALID, ERROR_WINHTTP_SECURE_CERT_REVOKED,
        ERROR_WINHTTP_SECURE_CERT_REV_FAILED, ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE,
        ERROR_WINHTTP_SECURE_CHANNEL_ERROR, ERROR_WINHTTP_SECURE_FAILURE,
        ERROR_WINHTTP_SECURE_FAILURE_PROXY, ERROR_WINHTTP_SECURE_INVALID_CA,
        ERROR_WINHTTP_SECURE_INVALID_CERT, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_CONNECTION_INFO,
        WINHTTP_DISABLE_AUTHENTICATION, WINHTTP_DISABLE_COOKIES, WINHTTP_DISABLE_REDIRECTS,
        WINHTTP_FLAG_SECURE, WINHTTP_OPTION_CONNECTION_INFO, WINHTTP_OPTION_DISABLE_FEATURE,
        WINHTTP_QUERY_RAW_HEADERS_CRLF,
    },
    Security::Cryptography::{CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB},
    UI::{
        Shell::{NIF_ICON, NIF_INFO, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW},
        WindowsAndMessaging::IDI_APPLICATION,
    },
};

#[cfg(test)]
#[path = "tests/windows_calls.rs"]
mod native_calls;
#[cfg(test)]
use native_calls::{
    notification_pause, CreateWindowExW, CryptProtectData, CryptUnprotectData, DestroyWindow,
    GetLastError, LoadIconW, LocalFree, Shell_NotifyIconW, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpQueryOption, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};

pub(crate) fn protect(bytes: &[u8], encrypt: bool) -> crate::Result<Vec<u8>> {
    let _scope = tracing::info_span!("dpapi", request_id = %jchtools_foundation::logging::new_operation_id(), attempt=1,
        operation=if encrypt { "protect" } else { "unprotect" }).entered();
    let began = std::time::Instant::now();
    tracing::debug!(
        event = "meeting_dpapi_started",
        scope = "current_user",
        "调用 Windows 凭据保护"
    );
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).map_err(|_| "凭据过长")?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let flags = CRYPTPROTECT_UI_FORBIDDEN;
    let ok = if encrypt {
        // SAFETY: 输入切片在调用期间有效，输出由当前用户 DPAPI 分配，不请求交互。
        unsafe {
            CryptProtectData(
                &raw const input,
                null(),
                null(),
                null(),
                null(),
                flags,
                &raw mut output,
            )
        }
    } else {
        // SAFETY: 同上，输入为只读密文，不要求返回说明文本。
        unsafe {
            CryptUnprotectData(
                &raw const input,
                null_mut(),
                null(),
                null(),
                null(),
                flags,
                &raw mut output,
            )
        }
    };
    if ok == 0 || output.pbData.is_null() {
        // SAFETY: 仅在 DPAPI 返回失败时立即读取当前线程错误。
        let code = (ok == 0).then(|| unsafe { GetLastError() });
        tracing::warn!(
            event = "meeting_dpapi_failed",
            operation = if encrypt { "protect" } else { "unprotect" },
            error_code = code,
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(began),
            output_missing = output.pbData.is_null(),
            "凭据保护操作失败"
        );
        return Err("无法保护或读取凭据，请在设置中重新保存".into());
    }
    // SAFETY: DPAPI 成功返回具有 cbData 个字节的可写本地缓冲区。
    let data = unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let copy = data.to_vec();
    data.fill(0);
    // SAFETY: 仅释放一次本次 DPAPI 调用返回的缓冲区。
    unsafe { LocalFree(output.pbData.cast()) };
    tracing::debug!(
        event = "meeting_dpapi_completed",
        operation = if encrypt { "protect" } else { "unprotect" },
        elapsed_ms = jchtools_foundation::logging::elapsed_ms(began),
        "凭据保护操作完成"
    );
    Ok(copy)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn last_error(stage: &str) -> Error {
    // SAFETY: 仅获取当前调用线程最近的系统错误。
    let code = unsafe { GetLastError() };
    tracing::warn!(
        event = "meeting_transport_error",
        stage,
        code,
        "内网请求失败"
    );
    match code {
        ERROR_WINHTTP_SECURE_FAILURE
        | ERROR_WINHTTP_SECURE_FAILURE_PROXY
        | ERROR_WINHTTP_SECURE_CHANNEL_ERROR
        | ERROR_WINHTTP_SECURE_INVALID_CA
        | ERROR_WINHTTP_SECURE_CERT_CN_INVALID
        | ERROR_WINHTTP_SECURE_CERT_DATE_INVALID
        | ERROR_WINHTTP_SECURE_CERT_REVOKED
        | ERROR_WINHTTP_SECURE_CERT_REV_FAILED
        | ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE
        | ERROR_WINHTTP_SECURE_INVALID_CERT
        | ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED => Error::Certificate,
        _ => Error::Network,
    }
}
fn check(ok: i32, stage: &str) -> Reply<()> {
    if ok == 0 {
        let error = last_error(stage);
        tracing::warn!(event="meeting_transport_stage_failed", stage, error_type=?error, "WinHTTP 阶段失败");
        Err(error)
    } else {
        tracing::debug!(
            event = "meeting_transport_stage_completed",
            stage,
            "WinHTTP 阶段完成"
        );
        Ok(())
    }
}
struct Handle(*mut c_void);
impl Handle {
    fn take(h: *mut c_void, stage: &str) -> Reply<Self> {
        if h.is_null() {
            Err(last_error(stage))
        } else {
            Ok(Self(h))
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: 句柄来自成功的 WinHTTP 调用，由本对象独占并按逆序释放。
        unsafe { WinHttpCloseHandle(self.0) };
    }
}
// 只读已完成请求的地址信息，不发起代理探测或 DNS 请求。
fn connection_address(
    address: &windows_sys::Win32::Networking::WinSock::SOCKADDR_STORAGE,
) -> Option<std::net::SocketAddr> {
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, SOCKADDR_IN, SOCKADDR_IN6};
    let ptr = std::ptr::from_ref(address);
    match address.ss_family {
        AF_INET => {
            // SAFETY: WinHTTP 返回的地址族是 IPv4，存储区满足 SOCKADDR_IN 的尺寸和对齐。
            let endpoint = unsafe { &*ptr.cast::<SOCKADDR_IN>() };
            // SAFETY: IPv4 地址联合体按网络字节序读取其四个字节。
            let ip = unsafe { endpoint.sin_addr.S_un.S_addr }.to_ne_bytes();
            Some((ip, u16::from_be(endpoint.sin_port)).into())
        }
        AF_INET6 => {
            // SAFETY: 地址族为 IPv6，存储区包含完整且对齐的 SOCKADDR_IN6。
            let endpoint = unsafe { &*ptr.cast::<SOCKADDR_IN6>() };
            // SAFETY: IPv6 地址联合体的 Byte 成员是 16 个网络序字节。
            let ip = unsafe { endpoint.sin6_addr.u.Byte };
            Some((ip, u16::from_be(endpoint.sin6_port)).into())
        }
        _ => None,
    }
}

fn observe_connection(handle: &Handle) {
    let mut info = WINHTTP_CONNECTION_INFO::default();
    let mut bytes = u32::try_from(std::mem::size_of_val(&info)).unwrap_or_default();
    info.cbSize = bytes;
    // SAFETY: 响应已到达，当前请求句柄仍有效，缓冲区与指定的选项匹配。
    if unsafe {
        WinHttpQueryOption(
            handle.0,
            WINHTTP_OPTION_CONNECTION_INFO,
            (&raw mut info).cast(),
            &raw mut bytes,
        )
    } == 0
    {
        // SAFETY: 紧接失败的查询读取当前线程错误码。
        let error_code = unsafe { GetLastError() };
        tracing::warn!(
            event = "meeting_connection_unavailable",
            error_code,
            decision = "continue",
            "系统未提供连接地址"
        );
        return;
    }
    tracing::debug!(event = "meeting_connection_observed", local = ?connection_address(&info.LocalAddress),
        peer = ?connection_address(&info.RemoteAddress), proxy_mode = "direct",
        "WinHTTP 直连会话的本地地址和对端地址");
}

pub(crate) struct Http(Handle);
impl Http {
    pub(crate) fn new() -> Reply<Self> {
        tracing::debug!(
            event = "meeting_transport_open",
            proxy_mode = "direct",
            system_proxy_used = false,
            environment_proxy_used = false,
            tls_validation = "windows_default",
            timeout_ms = 30000,
            "创建会议网络会话"
        );
        // SAFETY: 仅本会议会话直连。代理参数为空，用户代理字符串以零结尾。
        let session = Handle::take(
            unsafe {
                WinHttpOpen(wide("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36").as_ptr(),WINHTTP_ACCESS_TYPE_NO_PROXY,null(),null(),0)
            },
            "open",
        )?;
        // SAFETY: session 有效，四个阶段超时均为毫秒。
        check(
            unsafe { WinHttpSetTimeouts(session.0, 30000, 30000, 30000, 30000) },
            "timeouts",
        )?;
        tracing::debug!(
            event = "meeting_transport_ready",
            cookie_policy = "client_memory",
            proxy_mode = "direct",
            access_type = WINHTTP_ACCESS_TYPE_NO_PROXY,
            timeout_ms = 30000,
            "会议直连会话已建立"
        );
        Ok(Self(session))
    }
}

impl Transport for Http {
    fn reset(&mut self) -> Reply<()> {
        *self = Self::new()?;
        Ok(())
    }
    fn request(
        &mut self,
        url: &url::Url,
        headers: &str,
        body: Option<&[u8]>,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<Response> {
        tracing::debug!(event="meeting_transport_started", target=%url.origin().ascii_serialization(), method=if body.is_some() { "POST" } else { "GET" }, proxy_mode="direct", access_type=WINHTTP_ACCESS_TYPE_NO_PROXY, "开始 WinHTTP 请求");
        let host = wide(url.host_str().ok_or(Error::Redirect)?);
        let port = url.port_or_known_default().ok_or(Error::Redirect)?;
        let path = wide(&url[url::Position::BeforePath..url::Position::AfterQuery]);
        let verb = wide(if body.is_some() { "POST" } else { "GET" });
        // SAFETY: host 由已校验 URL 提取并以零结尾，连接从属于会话。
        let conn = Handle::take(
            unsafe { WinHttpConnect(self.0 .0, host.as_ptr(), port, 0) },
            "connect",
        )?;
        // SAFETY: 路径、方法和连接在整个同步请求期间有效，使用默认 TLS 验证。
        let h = Handle::take(
            unsafe {
                WinHttpOpenRequest(
                    conn.0,
                    verb.as_ptr(),
                    path.as_ptr(),
                    null(),
                    null(),
                    null(),
                    WINHTTP_FLAG_SECURE,
                )
            },
            "open_request",
        )?;
        let disabled =
            WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION | WINHTTP_DISABLE_COOKIES;
        // SAFETY: 该选项接收一个 DWORD，不允许系统重放登录信息或重定向预约。
        check(
            unsafe {
                WinHttpSetOption(
                    h.0,
                    WINHTTP_OPTION_DISABLE_FEATURE,
                    (&raw const disabled).cast(),
                    4,
                )
            },
            "disable_redirect_auth_cookies",
        )?;
        let len = u32::try_from(body.map_or(0, <[u8]>::len)).map_err(|_| Error::Protocol)?;
        let data = body.map_or(null(), |s| s.as_ptr().cast());
        let headers = wide(headers);
        // 请求已准备完成，发送前才交由调用者裁决是否允许发送。
        if cancel() {
            return Err(Error::Cancelled);
        }
        // SAFETY: 请求头以零结尾，data 指向 len 字节，直到接收完成均有效。
        check(
            unsafe { WinHttpSendRequest(h.0, headers.as_ptr(), u32::MAX, data, len, len, 0) },
            "send",
        )?;
        // SAFETY: 已发送的同步请求，保留参数必须为空。
        check(
            unsafe { WinHttpReceiveResponse(h.0, null_mut()) },
            "receive",
        )?;
        observe_connection(&h);
        let mut raw = vec![0u16; 65536];
        let mut bytes = 131_072_u32;
        // SAFETY: 缓冲区可写 131072 字节，长度以字节为单位返回。
        check(
            unsafe {
                WinHttpQueryHeaders(
                    h.0,
                    WINHTTP_QUERY_RAW_HEADERS_CRLF,
                    null(),
                    raw.as_mut_ptr().cast(),
                    &raw mut bytes,
                    null_mut(),
                )
            },
            "headers",
        )?;
        let headers = String::from_utf16_lossy(&raw[..bytes as usize / 2]);
        let status = headers
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| {
                tracing::warn!(
                    event = "meeting_transport_stage_failed",
                    stage = "status_parse",
                    "响应状态无效"
                );
                Error::Protocol
            })?;
        tracing::debug!(
            event = "meeting_transport_response",
            status,
            "已收到 HTTP 响应"
        );
        // 限流已由状态码确认，重试时间取自响应头；正文中断不能改变这次结果。
        if status == 429 {
            tracing::info!(
                event = "meeting_transport_rate_limited",
                status,
                body_read = false,
                "已收到限流响应头，不读取正文"
            );
            return Ok(Response {
                status,
                headers,
                body: serde_json::Value::Null,
            });
        }
        let mut result = Vec::new();
        let mut chunk = [0u8; 8192];
        let started = std::time::Instant::now();
        loop {
            let mut read = 0;
            // SAFETY: chunk 是固定 8192 字节的可写数组，read 为输出参数。
            if unsafe { WinHttpReadData(h.0, chunk.as_mut_ptr().cast(), 8192, &raw mut read) } == 0
            {
                let error = last_error("read");
                tracing::warn!(event="meeting_transport_stage_failed", stage="read",
                    response_bytes=result.len(), error_type=?error, "响应读取中断");
                return Err(error);
            }
            if read == 0 {
                break;
            }
            if result.len() >= 4 * 1024 * 1024 || started.elapsed().as_secs() > 30 {
                tracing::warn!(
                    event = "meeting_transport_stage_failed",
                    stage = "read_limit",
                    response_bytes = result.len(),
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
                    "响应读取超过限制"
                );
                return Err(Error::Protocol);
            }
            result.extend_from_slice(&chunk[..read as usize]);
        }
        tracing::debug!(
            event = "meeting_transport_completed",
            status,
            response_bytes = result.len(),
            "WinHTTP 响应读取完成"
        );
        Ok(Response {
            status,
            headers,
            body: serde_json::from_slice(&result).unwrap_or_default(),
        })
    }
}

fn title<const N: usize>(s: &str) -> [u16; N] {
    let mut output = [0; N];
    for (item, c) in output.iter_mut().take(N - 1).zip(s.encode_utf16()) {
        *item = c;
    }
    output
}
pub(crate) fn notify() {
    // SAFETY: 使用系统内置静态窗口类作为通知所有者，不显示窗口，不安装回调。
    let window = unsafe {
        CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            null(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        )
    };
    if window.is_null() {
        return;
    }
    // SAFETY: 加载系统共享图标，无需销毁。
    let icon = unsafe { LoadIconW(null_mut(), IDI_APPLICATION) };
    let mut data = NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or_default(),
        hWnd: window,
        uID: 1,
        uFlags: NIF_ICON,
        hIcon: icon,
        szInfoTitle: title("会议预约成功"),
        szInfo: title("请在秒启工具箱的会议预约页查看详情。"),
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    // SAFETY: data、窗口和图标在通知期间有效。
    if unsafe { Shell_NotifyIconW(NIM_ADD, &raw const data) } != 0 {
        data.uFlags = NIF_INFO;
        // SAFETY: 更新已注册的同一窗口及图标。
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const data) } != 0 {
            notification_pause(std::time::Duration::from_secs(5));
        }
        // SAFETY: 删除本函数创建的临时通知图标。
        unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const data) };
    }
    // SAFETY: 由创建窗口的线程销毁唯一的窗口句柄。
    unsafe { DestroyWindow(window) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_and_title_encoding() {
        assert_eq!(wide(""), [0]);
        assert_eq!(wide("abc"), [97, 98, 99, 0]);
        let unicode = wide("é中");
        assert_eq!(unicode.len(), 3);
        assert_eq!(unicode[0], 0xe9);
        assert_eq!(unicode[2], 0);
        assert_eq!(title::<5>("ab"), [97, 98, 0, 0, 0]);
        assert_eq!(title::<5>("abcdef"), [97, 98, 99, 100, 0]);
        assert_eq!(title::<1>("abc"), [0]);
        let emoji = title::<4>("😀x");
        assert_eq!(emoji[3], 0);
        assert_ne!(emoji[0], 0);
    }

    #[test]
    fn handle_take_and_check_errors() {
        assert!(check(1, "test").is_ok());
        assert!(matches!(
            check(0, "test"),
            Err(Error::Network) | Err(Error::Certificate)
        ));
        assert!(matches!(
            last_error("test"),
            Error::Network | Error::Certificate
        ));
        assert!(Handle::take(null_mut(), "test").is_err());
    }

    #[test]
    fn connection_address_decoding() {
        use windows_sys::Win32::Networking::WinSock::{
            AF_INET, AF_INET6, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_STORAGE,
        };
        // SAFETY: 零值存储满足 SOCKADDR_STORAGE 的布局要求。
        let mut storage: SOCKADDR_STORAGE = unsafe { std::mem::zeroed() };
        assert_eq!(connection_address(&storage), None);
        storage.ss_family = AF_INET;
        // SAFETY: storage 的地址族已声明为 IPv4，布局与 SOCKADDR_IN 一致。
        let endpoint = unsafe { &mut *std::ptr::from_mut(&mut storage).cast::<SOCKADDR_IN>() };
        endpoint.sin_port = 443u16.to_be();
        endpoint.sin_addr.S_un.S_addr = u32::from_ne_bytes([192, 168, 0, 1]);
        assert_eq!(
            connection_address(&storage),
            Some(std::net::SocketAddr::from(([192, 168, 0, 1], 443)))
        );

        // SAFETY: 零值存储满足 SOCKADDR_STORAGE 的布局要求。
        let mut storage6: SOCKADDR_STORAGE = unsafe { std::mem::zeroed() };
        storage6.ss_family = AF_INET6;
        // SAFETY: storage6 的地址族已声明为 IPv6，布局与 SOCKADDR_IN6 一致。
        let endpoint6 = unsafe { &mut *std::ptr::from_mut(&mut storage6).cast::<SOCKADDR_IN6>() };
        endpoint6.sin6_port = 8443u16.to_be();
        endpoint6.sin6_addr.u.Byte = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        assert_eq!(
            connection_address(&storage6),
            Some(std::net::SocketAddr::from((
                [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                8443
            )))
        );
    }
}
