use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, LazyLock,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use arboard::{Error, ImageData};
use image::codecs::png::PngDecoder;
use jchtools_foundation::logging::elapsed_ms;
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{HWND, WAIT_FAILED, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, SetEvent, INFINITE},
        UI::WindowsAndMessaging::{
            HWND_MESSAGE, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, WM_CLIPBOARDUPDATE,
            WM_QUIT,
        },
    },
};

#[cfg(test)]
use self::tests::native::*;
#[cfg(not(test))]
use arboard::Clipboard;
#[cfg(not(test))]
use windows_sys::Win32::{
    System::{
        DataExchange::{
            AddClipboardFormatListener, CloseClipboard, CountClipboardFormats, GetClipboardData,
            GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
            RegisterClipboardFormatW, RemoveClipboardFormatListener,
        },
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
    },
    UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW,
    },
};

// Standard clipboard format IDs (Winuser.h); Windows exposes them through
// windows-sys's Ole module, which otherwise isn't needed by this adapter.
const CF_BITMAP: u32 = 2;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
const COMPONENT: &str = "red_zone_clipboard_source";
const PEER: &str = "Win32 剪贴板";
const UNREADABLE: &str = "无法读取剪贴板内容";
const EMPTY: &str = "剪贴板内容为空";
const UNSUPPORTED: &str = "剪贴板格式不受支持";
const FILE_LIST: &str = "已跳过文件或目录列表";
const MIXED: &str = "已跳过同时含有文字和图片的内容";
const MULTI_IMAGE: &str = "已跳过多帧图片";

pub(super) enum Payload {
    Text(String),
    Image(ImageData<'static>),
}

impl Payload {
    fn into_read(self) -> Read {
        let empty = match &self {
            Self::Text(text) => text.is_empty(),
            Self::Image(image) => image.width == 0 || image.height == 0 || image.bytes.is_empty(),
        };
        if empty {
            Read::Skipped(EMPTY)
        } else {
            Read::Payload(self)
        }
    }
}

pub(super) enum Read {
    Payload(Payload),
    Skipped(&'static str),
    Busy,
    Stale,
}

pub(super) struct Watch {
    stop: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
    operation_id: u64,
}

type Ready = mpsc::SyncSender<Result<(), &'static str>>;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Event {
    Changed(u32),
    Failed,
}

// 订阅成功后，只有收到停止信号才算正常退出；线程展开时也要唤醒后台。
struct Listening<'a>(Option<&'a dyn Fn(Event)>);

impl Drop for Listening<'_> {
    fn drop(&mut self) {
        if let Some(notify) = self.0 {
            notify(Event::Failed);
        }
    }
}

impl Watch {
    pub(super) fn start(on_change: impl Fn(Event) + Send + 'static) -> Result<Self, String> {
        Self::start_with(on_change, listen)
    }

    pub(super) fn start_with<F: Fn(Event) + Send + 'static>(
        on_change: F,
        run_listener: impl FnOnce(u64, &OwnedHandle, &Ready, F) + Send + 'static,
    ) -> Result<Self, String> {
        let operation_id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            operation_id,
            component = COMPONENT,
            peer = PEER,
            direction = "out",
            stage = "subscribe",
            "clipboard_request"
        );
        // SAFETY: 使用默认安全属性和匿名事件，不借用调用方缓冲区。
        let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
        if handle.is_null() {
            log_os_error(operation_id, "CreateEventW", &io::Error::last_os_error());
            return Err("无法创建剪贴板监听停止事件".into());
        }
        // SAFETY: CreateEventW returned a new, uniquely owned kernel handle.
        let stop = Arc::new(unsafe { OwnedHandle::from_raw_handle(handle) });
        let (ready, started) = mpsc::sync_channel(1);
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("red-zone-clipboard-listener".into())
            .spawn(move || run_listener(operation_id, &thread_stop, &ready, on_change))
            .map_err(|err| {
                log_os_error(operation_id, "spawn_listener", &err);
                "无法启动剪贴板监听线程".to_owned()
            })?;
        match started.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                thread: Some(thread),
                operation_id,
            }),
            result => {
                let _ = thread.join();
                if let Ok(Err(reason)) = result {
                    Err(reason.into())
                } else {
                    tracing::error!(
                        operation_id,
                        component = COMPONENT,
                        peer = PEER,
                        stage = "subscribe",
                        outcome = "listener_exited",
                        "clipboard_result"
                    );
                    Err("剪贴板监听线程启动时意外退出".into())
                }
            }
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let operation_id = self.operation_id;
        tracing::info!(
            operation_id,
            component = COMPONENT,
            peer = PEER,
            direction = "out",
            stage = "unsubscribe",
            "clipboard_request"
        );
        // SAFETY: 自身持有事件句柄，调用期间不会关闭。
        if unsafe { SetEvent(self.stop.as_raw_handle()) } == 0 {
            log_os_error(operation_id, "SetEvent", &io::Error::last_os_error());
        }
        if self
            .thread
            .take()
            .is_some_and(|thread| thread.join().is_err())
        {
            tracing::error!(
                operation_id,
                component = COMPONENT,
                peer = PEER,
                stage = "unsubscribe",
                outcome = "listener_panicked",
                "clipboard_result"
            );
        }
    }
}

struct Listener {
    window: HWND,
    subscribed: bool,
    operation_id: u64,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let operation_id = self.operation_id;
        if self.subscribed {
            // SAFETY: 在创建该窗口的线程上取消已建立的订阅。
            if unsafe { RemoveClipboardFormatListener(self.window) } == 0 {
                log_os_error(
                    operation_id,
                    "RemoveClipboardFormatListener",
                    &io::Error::last_os_error(),
                );
            } else {
                tracing::info!(
                    operation_id,
                    component = COMPONENT,
                    peer = PEER,
                    stage = "unsubscribe",
                    outcome = "removed",
                    "clipboard_result"
                );
            }
        }
        // SAFETY: 该窗口由当前线程创建，且此处只销毁一次。
        if unsafe { DestroyWindow(self.window) } == 0 {
            log_os_error(operation_id, "DestroyWindow", &io::Error::last_os_error());
        }
    }
}

fn listen(operation_id: u64, stop: &OwnedHandle, ready: &Ready, on_change: impl Fn(Event)) {
    let started = Instant::now();
    // The built-in static class supplies DefWindowProc behavior. We consume
    // WM_CLIPBOARDUPDATE in this thread's queue, so no callback pointer in the HWND is needed.
    // SAFETY: 类名为以零结尾的常量；只创建消息窗口，不传递用户指针。
    let window = unsafe {
        CreateWindowExW(
            0,
            w!("STATIC"),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            null_mut(),
            null(),
        )
    };
    if window.is_null() {
        log_os_error(operation_id, "CreateWindowExW", &io::Error::last_os_error());
        let _ = ready.send(Err("无法创建剪贴板监听窗口"));
        return;
    }
    let mut listener = Listener {
        window,
        subscribed: false,
        operation_id,
    };
    // 先记启动基线。订阅后已排队的首次更新不能被新的基线吸收。
    let mut last = sequence();
    // SAFETY: 非空窗口句柄由当前线程所有，存续至监听退出。
    if unsafe { AddClipboardFormatListener(window) } == 0 {
        log_os_error(
            operation_id,
            "AddClipboardFormatListener",
            &io::Error::last_os_error(),
        );
        let _ = ready.send(Err("无法订阅当前会话的剪贴板更新"));
        return;
    }
    listener.subscribed = true;
    tracing::info!(
        operation_id,
        component = COMPONENT,
        peer = PEER,
        stage = "subscribe",
        outcome = "listening",
        sequence = last,
        elapsed_ms = elapsed_ms(started),
        "clipboard_result"
    );
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut listening = Listening(Some(&on_change));
    let handle = stop.as_raw_handle();
    let mut msg = MSG::default();
    loop {
        // Waiting on a separate stop event lets shutdown win even when the
        // message queue is full or receives a continuous stream of updates.
        // SAFETY: 传入单元素句柄地址，事件句柄在整个等待期间有效。
        let event = unsafe {
            MsgWaitForMultipleObjectsEx(
                1,
                &raw const handle,
                INFINITE,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if event == WAIT_OBJECT_0 {
            listening.0 = None;
            break;
        }
        if event == WAIT_FAILED {
            log_os_error(
                operation_id,
                "MsgWaitForMultipleObjectsEx",
                &io::Error::last_os_error(),
            );
            break;
        }
        // SAFETY: MSG 是可写的本地槽；只读取当前线程的消息。
        if unsafe { PeekMessageW(&raw mut msg, null_mut(), 0, 0, PM_REMOVE) } == 0 {
            continue;
        }
        if msg.message == WM_QUIT {
            tracing::error!(
                operation_id,
                component = COMPONENT,
                peer = PEER,
                stage = "WM_QUIT",
                outcome = "listener_exited",
                "剪贴板监听收到意外退出消息"
            );
            break;
        }
        if msg.hwnd == window && msg.message == WM_CLIPBOARDUPDATE {
            let current = sequence();
            if current != 0 && current != last {
                last = current;
                tracing::info!(
                    operation_id,
                    component = COMPONENT,
                    peer = PEER,
                    direction = "in",
                    stage = "WM_CLIPBOARDUPDATE",
                    sequence = current,
                    "clipboard_notification"
                );
                on_change(Event::Changed(current));
            }
        } else {
            // SAFETY: 消息来自当前线程的 PeekMessageW，结构在调用期间有效。
            unsafe { DispatchMessageW(&raw const msg) };
        }
    }
}

pub(super) fn sequence() -> u32 {
    // SAFETY: 无参数，只查询当前会话剪贴板序号。
    unsafe { GetClipboardSequenceNumber() }
}

pub(super) fn read_at(expected: u32) -> Read {
    let request_id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    let started = Instant::now();
    tracing::info!(
        request_id,
        component = COMPONENT,
        peer = PEER,
        direction = "out",
        stage = "read",
        sequence = expected,
        "clipboard_request"
    );
    let read = stable_read(expected, sequence, || read_native(expected, request_id));
    let elapsed_ms = elapsed_ms(started);
    match &read {
        Read::Payload(Payload::Text(text)) => {
            tracing::info!(
                request_id,
                component = COMPONENT,
                peer = PEER,
                stage = "read",
                outcome = "text",
                bytes = text.len(),
                elapsed_ms,
                "clipboard_result"
            );
        }
        Read::Payload(Payload::Image(image)) => {
            tracing::info!(
                request_id,
                component = COMPONENT,
                peer = PEER,
                stage = "read",
                outcome = "image",
                bytes = image.bytes.len(),
                elapsed_ms,
                "clipboard_result"
            );
        }
        Read::Skipped(reason) => {
            tracing::info!(
                request_id,
                component = COMPONENT,
                peer = PEER,
                stage = "read",
                outcome = "skipped",
                reason,
                elapsed_ms,
                "clipboard_result"
            );
        }
        Read::Busy => {
            tracing::warn!(
                request_id,
                component = COMPONENT,
                peer = PEER,
                stage = "read",
                outcome = "busy",
                elapsed_ms,
                "clipboard_result"
            );
        }
        Read::Stale => {
            tracing::info!(
                request_id,
                component = COMPONENT,
                peer = PEER,
                stage = "read",
                outcome = "stale",
                elapsed_ms,
                "clipboard_result"
            );
        }
    }
    read
}

fn stable_read(expected: u32, current: impl Fn() -> u32, read: impl FnOnce() -> Read) -> Read {
    if expected == 0 || current() != expected {
        return Read::Stale;
    }
    let result = read();
    if current() == expected {
        result
    } else {
        Read::Stale
    }
}

#[derive(Default)]
struct Formats {
    files: bool,
    text: bool,
    image: bool,
    empty: bool,
}

enum Format {
    Text,
    Image,
}

impl Formats {
    fn select(&self) -> Result<Format, &'static str> {
        match (self.files, self.text, self.image, self.empty) {
            (true, _, _, _) => Err(FILE_LIST),
            (_, true, true, _) => Err(MIXED),
            (_, true, false, _) => Ok(Format::Text),
            (_, false, true, _) => Ok(Format::Image),
            (_, _, _, true) => Err(EMPTY),
            _ => Err(UNSUPPORTED),
        }
    }
}

struct RegisteredFormats {
    png: u32,
    file_lists: [u32; 5],
}

fn registered_formats() -> Result<&'static RegisteredFormats, i32> {
    static IDS: LazyLock<Result<RegisteredFormats, i32>> = LazyLock::new(load_formats);
    IDS.as_ref().map_err(|&code| code)
}

fn load_formats() -> Result<RegisteredFormats, i32> {
    fn register(name: *const u16) -> Result<u32, i32> {
        // SAFETY: 所有调用点传入以零结尾的 UTF-16 常量。
        let id = unsafe { RegisterClipboardFormatW(name) };
        if id != 0 {
            Ok(id)
        } else {
            Err(io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or_default())
        }
    }
    Ok(RegisteredFormats {
        png: register(w!("PNG"))?,
        file_lists: [
            register(w!("FileGroupDescriptor"))?,
            register(w!("FileGroupDescriptorW"))?,
            register(w!("FileContents"))?,
            register(w!("FileName"))?,
            register(w!("FileNameW"))?,
        ],
    })
}

struct OpenedClipboard(u64);

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        // SAFETY: 仅在同一线程已成功打开剪贴板后构造守卫。
        if unsafe { CloseClipboard() } == 0 {
            log_os_error(self.0, "CloseClipboard", &io::Error::last_os_error());
        }
    }
}

/// 在最终序号检查和进程创建期间持有 Windows 剪贴板的排他打开权。
pub(super) fn hold_for_submission<T>(submit: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let request_id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    tracing::info!(request_id, component = COMPONENT, peer = PEER, stage = "reserve_for_submit", "clipboard_request");
    // SAFETY: 空窗口句柄按 Win32 约定使用当前任务；不写剪贴板。
    if unsafe { OpenClipboard(null_mut()) } == 0 {
        log_os_error(request_id, "OpenClipboard", &io::Error::last_os_error());
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let _opened = OpenedClipboard(request_id);
    let result = submit();
    tracing::info!(request_id, component = COMPONENT, peer = PEER, stage = "reserve_for_submit", submitted = result.is_ok(), "clipboard_result");
    result
}

fn available(id: u32) -> bool {
    // SAFETY: 只按系统格式编号查询，无指针参数。
    unsafe { IsClipboardFormatAvailable(id) != 0 }
}

fn read_native(expected: u32, request_id: u64) -> Read {
    read_native_with(expected, request_id, registered_formats())
}

fn read_native_with(
    expected: u32,
    request_id: u64,
    formats: Result<&RegisteredFormats, i32>,
) -> Read {
    let ids = match formats {
        Ok(ids) => ids,
        Err(code) => {
            tracing::error!(
                request_id,
                component = COMPONENT,
                peer = PEER,
                stage = "RegisterClipboardFormatW",
                os_error = code,
                outcome = "failed",
                "clipboard_result"
            );
            return Read::Skipped(UNREADABLE);
        }
    };
    let selected = {
        // SAFETY: 空窗口句柄按 Win32 约定使用当前任务；不写剪贴板。
        if unsafe { OpenClipboard(null_mut()) } == 0 {
            let error = io::Error::last_os_error();
            tracing::warn!(
                request_id,
                component = COMPONENT,
                peer = PEER,
                stage = "OpenClipboard",
                os_error = error.raw_os_error(),
                outcome = "unavailable",
                "clipboard_result"
            );
            return Read::Busy;
        }
        let _opened = OpenedClipboard(request_id);
        if sequence() != expected {
            return Read::Stale;
        }
        let formats = Formats {
            files: available(CF_HDROP) || ids.file_lists.iter().copied().any(available),
            // Windows also advertises Unicode text for ANSI/OEM text that it can synthesize.
            text: available(CF_UNICODETEXT),
            image: [ids.png, CF_DIBV5, CF_DIB, CF_BITMAP]
                .into_iter()
                .any(available),
            // SAFETY: 本线程已打开剪贴板；只查询格式数量。
            empty: unsafe { CountClipboardFormats() == 0 },
        };
        match formats.select() {
            Ok(Format::Image) if available(ids.png) => {
                // arboard decodes a PNG's default image even if it also includes
                // animation frames. Classify these before asking it for pixels.
                match animated_png(ids.png, request_id) {
                    Ok(true) => return Read::Skipped(MULTI_IMAGE),
                    Ok(false) => Format::Image,
                    Err(()) => return Read::Skipped(UNREADABLE),
                }
            }
            Ok(selected) => selected,
            Err(reason) => return Read::Skipped(reason),
        }
    };
    // arboard takes its own clipboard lock. Sequence checks on both sides of
    // that lock prevent a different update from supplying this snapshot.
    if sequence() != expected {
        return Read::Stale;
    }
    let mut clipboard = match Clipboard::new() {
        Ok(clipboard) => clipboard,
        Err(err) => return map_adapter_error(&err, request_id),
    };
    let payload = match selected {
        Format::Text => clipboard.get_text().map(Payload::Text),
        Format::Image => clipboard.get_image().map(Payload::Image),
    };
    match payload {
        Ok(payload) => payload.into_read(),
        Err(err) => map_adapter_error(&err, request_id),
    }
}

fn animated_png(format: u32, request_id: u64) -> Result<bool, ()> {
    // SAFETY: 剪贴板在当前线程打开，格式为已登记的 PNG。
    let handle = unsafe { GetClipboardData(format) };
    if handle.is_null() {
        log_os_error(
            request_id,
            "GetClipboardData(PNG)",
            &io::Error::last_os_error(),
        );
        return Err(());
    }
    // SAFETY: 非空句柄来自仍在打开的 PNG 剪贴板格式。
    let size = unsafe { GlobalSize(handle) };
    if size == 0 || size > isize::MAX as usize {
        tracing::warn!(
            request_id,
            component = COMPONENT,
            peer = PEER,
            stage = "GlobalSize(PNG)",
            outcome = "invalid_size",
            "clipboard_result"
        );
        return Err(());
    }
    // SAFETY: 剪贴板仍在打开，锁定范围只覆盖同步读取。
    let data = unsafe { GlobalLock(handle) };
    if data.is_null() {
        log_os_error(request_id, "GlobalLock(PNG)", &io::Error::last_os_error());
        return Err(());
    }
    // SAFETY: This HGLOBAL belongs to the open clipboard, has been locked,
    // and remains borrowed only for the synchronous header check below.
    let result = {
        // SAFETY: 地址非空且已锁定，大小没有超过 isize::MAX。
        let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size) };
        PngDecoder::new(io::Cursor::new(bytes)).and_then(|decoder| decoder.is_apng())
    };
    // SAFETY: 对上面唯一一次成功锁定做解锁，切片已不再使用。
    unsafe { GlobalUnlock(handle) };
    result.map_err(|_| {
        tracing::warn!(
            request_id,
            component = COMPONENT,
            peer = PEER,
            stage = "decode_png_header",
            outcome = "invalid_png",
            "clipboard_result"
        );
    })
}

fn map_adapter_error(err: &Error, request_id: u64) -> Read {
    if matches!(err, Error::ClipboardOccupied) {
        return Read::Busy;
    }
    let outcome = match err {
        Error::ContentNotAvailable => "unavailable",
        Error::ConversionFailure => "invalid_payload",
        _ => "failed",
    };
    tracing::warn!(
        request_id,
        component = COMPONENT,
        peer = PEER,
        stage = "arboard_read",
        outcome,
        "clipboard_result"
    );
    Read::Skipped(UNREADABLE)
}

fn log_os_error(request_id: u64, stage: &str, error: &io::Error) {
    tracing::error!(
        request_id,
        component = COMPONENT,
        peer = PEER,
        stage,
        os_error = error.raw_os_error(),
        outcome = "failed",
        "clipboard_result"
    );
}

#[cfg(test)]
mod tests;
