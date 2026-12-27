//! 仅替代 Windows 外部调用；HTTP 编解码、会话、预约命令和通知流程仍走产品实现。
#![allow(non_snake_case)]
use super::*;
use std::{cell::RefCell, collections::VecDeque, time::Duration};

struct Packet {
    headers: Vec<u16>,
    chunks: VecDeque<Vec<u8>>,
    read_error: bool,
    address_known: bool,
}
impl Packet {
    fn new(status: &str, headers: &str, body: &[u8]) -> Self {
        Self {
            headers: format!("HTTP/1.1 {status}\r\n{headers}\r\n")
                .encode_utf16()
                .collect(),
            chunks: body.chunks(8 * 1024).map(<[u8]>::to_vec).collect(),
            read_error: false,
            address_known: true,
        }
    }
}

#[derive(Default)]
struct Script {
    packets: VecDeque<Result<Packet, u32>>,
    response: Option<Packet>,
    error: u32,
    request_prepared: bool,
    sent_requests: usize,
    shell_window: bool,
    shell_registered: bool,
    shell_available: bool,
    shell_title: String,
    shell_duration: Option<Duration>,
}
thread_local! {
    static IO: RefCell<Script> = RefCell::new(Script::default());
}
fn reply_with(packets: impl IntoIterator<Item = Result<Packet, u32>>) {
    IO.with_borrow_mut(|io| {
        *io = Script {
            packets: packets.into_iter().collect(),
            ..Script::default()
        };
    });
}

pub(super) unsafe fn GetLastError() -> u32 {
    IO.with_borrow(|io| io.error)
}

// 每个测试线程只在内存中保存合成凭据；返回值仅为该线程的槽位编号。
thread_local! {
    static VAULT: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
    static DPAPI_OUTPUT: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

unsafe fn credential_call(
    input: *const CRYPT_INTEGER_BLOB,
    output: *mut CRYPT_INTEGER_BLOB,
    flags: u32,
    encrypt: bool,
) -> i32 {
    assert_eq!(flags, CRYPTPROTECT_UI_FORBIDDEN);
    // SAFETY: 调用方传入从有效切片构造的凭据容器。
    let input = unsafe { &*input };
    // SAFETY: 凭据容器的长度来自该切片，调用期间读取有效。
    let bytes = unsafe { std::slice::from_raw_parts(input.pbData, input.cbData as usize) };
    let result = VAULT.with_borrow_mut(|vault| {
        if encrypt {
            let key = vault.len().to_le_bytes();
            vault.push(bytes.to_vec());
            Some(key.to_vec())
        } else {
            bytes
                .try_into()
                .ok()
                .map(usize::from_le_bytes)
                .and_then(|index| vault.get(index).cloned())
        }
    });
    let Some(mut bytes) = result else {
        IO.with_borrow_mut(|io| io.error = 13);
        return 0;
    };
    let Ok(len) = u32::try_from(bytes.len()) else {
        return 0;
    };
    let blob = CRYPT_INTEGER_BLOB {
        cbData: len,
        pbData: bytes.as_mut_ptr(),
    };
    DPAPI_OUTPUT.with_borrow_mut(|slot| {
        assert!(slot.is_none(), "DPAPI 输出未释放");
        *slot = Some(bytes);
    });
    // SAFETY: output 指向调用方的可写容器，槽位拥有缓冲区至 LocalFree。
    unsafe { output.write(blob) };
    1
}

pub(super) unsafe fn CryptProtectData(
    input: *const CRYPT_INTEGER_BLOB,
    _: *const u16,
    _: *const CRYPT_INTEGER_BLOB,
    _: *const c_void,
    _: *const c_void,
    flags: u32,
    output: *mut CRYPT_INTEGER_BLOB,
) -> i32 {
    // SAFETY: 输入输出容器由与 Win32 相同的调用约定约束。
    unsafe { credential_call(input, output, flags, true) }
}

pub(super) unsafe fn CryptUnprotectData(
    input: *const CRYPT_INTEGER_BLOB,
    _: *mut *mut u16,
    _: *const CRYPT_INTEGER_BLOB,
    _: *const c_void,
    _: *const c_void,
    flags: u32,
    output: *mut CRYPT_INTEGER_BLOB,
) -> i32 {
    // SAFETY: 输入输出容器由与 Win32 相同的调用约定约束。
    unsafe { credential_call(input, output, flags, false) }
}

pub(super) unsafe fn LocalFree(data: *mut c_void) -> *mut c_void {
    DPAPI_OUTPUT.with_borrow_mut(|slot| {
        let Some(mut bytes) = slot.take() else {
            panic!("释放未分配的凭据缓冲区")
        };
        assert_eq!(bytes.as_mut_ptr().cast(), data);
        assert!(
            bytes.iter().all(|&byte| byte == 0),
            "凭据缓冲区释放前必须清零"
        );
    });
    null_mut()
}
pub(super) unsafe fn WinHttpOpen(
    _: *const u16,
    access: u32,
    _: *const u16,
    _: *const u16,
    _: u32,
) -> *mut c_void {
    if access == WINHTTP_ACCESS_TYPE_NO_PROXY {
        std::ptr::dangling_mut()
    } else {
        null_mut()
    }
}
pub(super) unsafe fn WinHttpSetTimeouts(_: *mut c_void, _: i32, _: i32, _: i32, _: i32) -> i32 {
    1
}
pub(super) unsafe fn WinHttpCloseHandle(_: *mut c_void) -> i32 {
    1
}
pub(super) unsafe fn WinHttpConnect(_: *mut c_void, _: *const u16, _: u16, _: u32) -> *mut c_void {
    std::ptr::dangling_mut()
}
pub(super) unsafe fn WinHttpOpenRequest(
    _: *mut c_void,
    _: *const u16,
    _: *const u16,
    _: *const u16,
    _: *const u16,
    _: *const *const u16,
    flags: u32,
) -> *mut c_void {
    if flags == WINHTTP_FLAG_SECURE {
        std::ptr::dangling_mut()
    } else {
        null_mut()
    }
}
pub(super) unsafe fn WinHttpSetOption(
    _: *mut c_void,
    option: u32,
    data: *const c_void,
    len: u32,
) -> i32 {
    if option != WINHTTP_OPTION_DISABLE_FEATURE || len != 4 {
        return 0;
    }
    // SAFETY: 该选项的调用方传入可读取的 DWORD。
    let flags = unsafe { data.cast::<u32>().read() };
    let prepared =
        flags == WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION | WINHTTP_DISABLE_COOKIES;
    IO.with_borrow_mut(|io| io.request_prepared = prepared);
    i32::from(prepared)
}
pub(super) unsafe fn WinHttpSendRequest(
    _: *mut c_void,
    _: *const u16,
    _: u32,
    _: *const c_void,
    _: u32,
    _: u32,
    _: usize,
) -> i32 {
    IO.with_borrow_mut(|io| io.sent_requests += 1);
    1
}
pub(super) unsafe fn WinHttpReceiveResponse(_: *mut c_void, _: *mut c_void) -> i32 {
    IO.with_borrow_mut(|io| match io.packets.pop_front() {
        Some(Ok(packet)) => {
            io.response = Some(packet);
            1
        }
        packet => {
            io.error = packet.and_then(Result::err).unwrap_or(12007);
            0
        }
    })
}
pub(super) unsafe fn WinHttpQueryOption(
    _: *mut c_void,
    _: u32,
    _: *mut c_void,
    _: *mut u32,
) -> i32 {
    IO.with_borrow(|io| i32::from(io.response.as_ref().is_some_and(|p| p.address_known)))
}
pub(super) unsafe fn WinHttpQueryHeaders(
    _: *mut c_void,
    _: u32,
    _: *const u16,
    destination: *mut c_void,
    bytes: *mut u32,
    _: *mut u32,
) -> i32 {
    IO.with_borrow(|io| {
        let Some(packet) = &io.response else { return 0 };
        let Ok(length) = u32::try_from(packet.headers.len() * 2) else {
            return 0;
        };
        // SAFETY: bytes 指向调用方的容量/长度参数。
        if length > unsafe { bytes.read() } {
            return 0;
        }
        // SAFETY: 目标至少有 length 字节，与源互不重叠。
        unsafe {
            packet
                .headers
                .as_ptr()
                .copy_to_nonoverlapping(destination.cast(), packet.headers.len())
        };
        // SAFETY: bytes 在调用期间可写。
        unsafe { bytes.write(length) };
        1
    })
}
pub(super) unsafe fn WinHttpReadData(
    _: *mut c_void,
    destination: *mut c_void,
    size: u32,
    read: *mut u32,
) -> i32 {
    IO.with_borrow_mut(|io| {
        let Some(packet) = &mut io.response else {
            return 0;
        };
        let Some(chunk) = packet.chunks.pop_front() else {
            if packet.read_error {
                io.error = 12030;
                return 0;
            }
            // SAFETY: read 指向调用方的已读取字节数。
            unsafe { read.write(0) };
            return 1;
        };
        let Ok(n) = u32::try_from(chunk.len()) else {
            return 0;
        };
        if n > size {
            return 0;
        }
        // SAFETY: 目标至少有 n 字节，与源互不重叠。
        unsafe {
            chunk
                .as_ptr()
                .copy_to_nonoverlapping(destination.cast(), chunk.len())
        };
        // SAFETY: read 在调用期间可写。
        unsafe { read.write(n) };
        1
    })
}

pub(super) unsafe fn CreateWindowExW(
    _: u32,
    _: *const u16,
    _: *const u16,
    _: u32,
    _: i32,
    _: i32,
    _: i32,
    _: i32,
    _: *mut c_void,
    _: *mut c_void,
    _: *mut c_void,
    _: *const c_void,
) -> *mut c_void {
    IO.with_borrow_mut(|io| {
        io.shell_window = io.shell_available;
        if io.shell_window {
            std::ptr::dangling_mut()
        } else {
            null_mut()
        }
    })
}
pub(super) unsafe fn LoadIconW(_: *mut c_void, _: *const u16) -> *mut c_void {
    std::ptr::dangling_mut()
}
pub(super) unsafe fn DestroyWindow(_: *mut c_void) -> i32 {
    IO.with_borrow_mut(|io| {
        io.shell_window = false;
    });
    1
}
pub(super) unsafe fn Shell_NotifyIconW(operation: u32, data: *const NOTIFYICONDATAW) -> i32 {
    // SAFETY: 调用方提供完整、有效的 Windows 通知数据。
    let data = unsafe { &*data };
    IO.with_borrow_mut(|io| {
        match operation {
            NIM_ADD if io.shell_window && data.uFlags == NIF_ICON => io.shell_registered = true,
            NIM_MODIFY if io.shell_registered && data.uFlags == NIF_INFO => {
                let end = data
                    .szInfoTitle
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(data.szInfoTitle.len());
                io.shell_title = String::from_utf16_lossy(&data.szInfoTitle[..end]);
            }
            NIM_DELETE => io.shell_registered = false,
            _ => return 0,
        }
        1
    })
}
pub(super) fn notification_pause(duration: Duration) {
    IO.with_borrow_mut(|io| io.shell_duration = Some(duration));
}

fn request(packets: impl IntoIterator<Item = Result<Packet, u32>>) -> Reply<Response> {
    reply_with(packets);
    let mut transport = Http::new()?;
    let url = url::Url::parse("https://example.invalid/path?q=1").map_err(|_| Error::Protocol)?;
    transport.request(&url, "Accept: application/json\r\n", Some(b"{}"), &|| false)
}

#[test]
fn transport_preserves_status_headers_and_multichunk_body() -> Reply<()> {
    let value = "会".repeat(4096);
    let body = serde_json::json!({"name": value}).to_string();
    let reply = request([Ok(Packet::new(
        "201 Created",
        "X-Test: kept\r\n",
        body.as_bytes(),
    ))])?;
    assert_eq!(reply.status, 201);
    assert!(reply.headers.contains("X-Test: kept\r\n"));
    assert_eq!(reply.body["name"], value);

    let mut html = Packet::new("302 Found", "Location: /next\r\n", b"<html>");
    html.address_known = false;
    let reply = request([Ok(html)])?;
    assert_eq!(reply.status, 302);
    assert!(reply.body.is_null());
    Ok(())
}

#[test]
fn transport_validates_status_and_does_not_hide_io_errors() {
    assert!(matches!(
        request([Err(ERROR_WINHTTP_SECURE_CERT_DATE_INVALID)]),
        Err(Error::Certificate)
    ));
    assert!(matches!(request([Err(12007)]), Err(Error::Network)));
    assert!(matches!(
        request([Ok(Packet::new("invalid", "", b"{}"))]),
        Err(Error::Protocol)
    ));
    let mut interrupted = Packet::new("200 OK", "", b"{");
    interrupted.read_error = true;
    assert!(matches!(request([Ok(interrupted)]), Err(Error::Network)));
    let mut limited = Packet::new("429 Too Many Requests", "Retry-After: 120\r\n", b"{");
    limited.read_error = true;
    let result = request([Ok(limited)]);
    crate::tests::set_clock(crate::tests::B);
    assert!(matches!(
        result.as_ref().map(crate::api::classify),
        Ok(crate::api::Booking::Limited(until)) if until == crate::tests::B + 120_000
    ));
    let large = Packet {
        chunks: (0..513).map(|_| vec![b' '; 8192]).collect(),
        ..Packet::new("200 OK", "", b"")
    };
    assert!(matches!(request([Ok(large)]), Err(Error::Protocol)));
}

#[test]
fn cancellation_after_request_preparation_prevents_sending() -> Reply<()> {
    reply_with([Ok(Packet::new("200 OK", "", b"{}"))]);
    let mut transport = Http::new()?;
    let url = url::Url::parse("https://example.invalid/path").map_err(|_| Error::Protocol)?;
    let cancel = || IO.with_borrow(|io| io.request_prepared);
    assert!(matches!(
        transport.request(&url, "", Some(b"{}"), &cancel),
        Err(Error::Cancelled)
    ));
    IO.with_borrow(|io| assert_eq!(io.sent_requests, 0));
    assert_eq!(
        transport.request(&url, "", Some(b"{}"), &|| false)?.status,
        200
    );
    IO.with_borrow(|io| assert_eq!(io.sent_requests, 1));
    Ok(())
}

#[test]
fn notification_shows_success_then_unregisters_temporary_icon() {
    reply_with([]);
    notify();
    IO.with_borrow(|io| assert!(io.shell_title.is_empty()));
    IO.with_borrow_mut(|io| io.shell_available = true);
    notify();
    IO.with_borrow(|io| {
        assert_eq!(io.shell_title, "会议预约成功");
        assert_eq!(io.shell_duration, Some(Duration::from_secs(5)));
        assert!(!io.shell_registered);
        assert!(!io.shell_window);
    });
}

fn login_packets() -> [Result<Packet, u32>; 5] {
    [
        Ok(Packet::new("200 OK", "", br#"{"statusCode":0}"#)),
        Ok(Packet::new(
            "302 Found",
            "Location: https://inner.welink.huawei.com/meetingroom/?code=demo\r\n",
            b"",
        )),
        Ok(Packet::new("200 OK", "", b"")),
        Ok(Packet::new("200 OK", "", b"")),
        Ok(Packet::new("200 OK", "", br#"{"token":"fixture"}"#)),
    ]
}

#[test]
fn public_login_and_query_use_the_saved_account_without_external_io() -> crate::Result<()> {
    crate::tests::fresh();
    reply_with(login_packets());
    crate::test_login("synthetic-user", "synthetic-password", &|| false)?;
    reply_with([Err(ERROR_WINHTTP_SECURE_INVALID_CA)]);
    assert_eq!(
        crate::test_login("synthetic-user", "synthetic-password", &|| false),
        Err(Error::Certificate.text().into())
    );

    crate::configure(Some(("synthetic-user", "synthetic-password")))?;
    let (_, epoch) = crate::account()?;
    reply_with(login_packets().into_iter().chain([Ok(Packet::new(
        "200 OK",
        "",
        br#"{"rooms":[{"id":7,"displayName":"U8-A","capacity":10}]}"#,
    ))]));
    let result = crate::query(" U8 ", 10, &epoch, &|| false)?;
    assert_eq!(
        result.rooms.iter().map(crate::Room::key).collect::<Vec<_>>(),
        ["7"]
    );
    assert_eq!(
        crate::query("U8", 10, &epoch, &|| true),
        Err(Error::Cancelled.text().into())
    );
    Ok(())
}
