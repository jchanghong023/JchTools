//! OCR 文本与最终 PNG/标准位图剪贴板写入、GUI 进程存活探测。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{protocol, CopyState};

use windows_sys::Win32::{
    Foundation::{GlobalFree, HGLOBAL, HINSTANCE, HWND},
    Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, OpenClipboard,
            RegisterClipboardFormatW, SetClipboardData,
        },
        Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
        Ole::{CF_DIB, CF_UNICODETEXT},
    },
    UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HMENU, HWND_MESSAGE},
};

pub(super) type CreateWindow = unsafe extern "system" fn(
    u32,
    *const u16,
    *const u16,
    u32,
    i32,
    i32,
    i32,
    i32,
    HWND,
    HMENU,
    HINSTANCE,
    *const std::ffi::c_void,
) -> HWND;
type DestroyWindowFn = unsafe extern "system" fn(HWND) -> i32;
type FreeMemory = unsafe extern "system" fn(HGLOBAL) -> HGLOBAL;

/// 剪贴板写入需要非空、由本线程拥有的 HWND；窗口不可见且不持有 OCR 正文。
struct ClipboardOwner(HWND, DestroyWindowFn);

impl ClipboardOwner {
    fn new(clipboard: &ClipboardApi) -> Self {
        const CLASS: [u16; 7] = [83, 84, 65, 84, 73, 67, 0]; // STATIC
                                                             // SAFETY: 系统类名带 NUL；message-only 窗口无正文、不抢焦点，由 owner 释放。
        let window = unsafe {
            (clipboard.create_window)(
                0,
                CLASS.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        Self(window, clipboard.destroy_window)
    }
}

impl Drop for ClipboardOwner {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 此 message-only 窗口由写入线程创建，独占销毁一次。
            unsafe { (self.1)(self.0) };
        }
    }
}
pub(super) fn copy_text(text: &str) -> Result<(), String> {
    copy_text_to(&SYSTEM_CLIPBOARD, text)
}

#[derive(Clone, Copy)]
enum AllocationFailure {
    Allocate,
    Lock,
}

trait Clipboard {
    type Memory;
    type Owner;

    /// fill 仅在成功分配并取得 size 字节的独占可写区域后同步调用。
    fn allocate(
        &self,
        size: usize,
        fill: impl FnOnce(*mut u8),
    ) -> Result<Self::Memory, AllocationFailure>;
    fn owner(&self) -> Option<Self::Owner>;
    fn open(&self, owner: &Self::Owner) -> bool;
    fn empty(&self) -> bool;
    fn write(&self, format: u32, memory: &mut Self::Memory) -> bool;
    fn close(&self) -> bool;
    fn png_format(&self) -> u32;
    fn sequence(&self) -> u32;
    fn retry_delay(&self, delay: Duration);
}

/// Win32 边界：实际复制事务与句柄所有权在本模块维护。
struct ClipboardApi {
    create_window: CreateWindow,
    destroy_window: DestroyWindowFn,
    allocate: unsafe extern "system" fn(u32, usize) -> HGLOBAL,
    lock: unsafe extern "system" fn(HGLOBAL) -> *mut std::ffi::c_void,
    unlock: unsafe extern "system" fn(HGLOBAL) -> i32,
    free: FreeMemory,
    open: unsafe extern "system" fn(HWND) -> i32,
    empty: unsafe extern "system" fn() -> i32,
    write: unsafe extern "system" fn(u32, HGLOBAL) -> HGLOBAL,
    close: unsafe extern "system" fn() -> i32,
    register_format: unsafe extern "system" fn(*const u16) -> u32,
    sequence: unsafe extern "system" fn() -> u32,
    wait: fn(Duration),
}

const SYSTEM_CLIPBOARD: ClipboardApi = ClipboardApi {
    create_window: CreateWindowExW,
    destroy_window: DestroyWindow,
    allocate: GlobalAlloc,
    lock: GlobalLock,
    unlock: GlobalUnlock,
    free: GlobalFree,
    open: OpenClipboard,
    empty: EmptyClipboard,
    write: SetClipboardData,
    close: CloseClipboard,
    register_format: RegisterClipboardFormatW,
    sequence: GetClipboardSequenceNumber,
    wait: std::thread::sleep,
};

impl Clipboard for ClipboardApi {
    type Memory = ClipboardMemory;
    type Owner = ClipboardOwner;

    fn allocate(
        &self,
        size: usize,
        fill: impl FnOnce(*mut u8),
    ) -> Result<Self::Memory, AllocationFailure> {
        // SAFETY: 分配可移动内存；句柄由 memory 独占。
        let handle = unsafe { (self.allocate)(GMEM_MOVEABLE, size) };
        let memory = ClipboardMemory(handle, self.free);
        if memory.0.is_null() {
            return Err(AllocationFailure::Allocate);
        }
        // SAFETY: memory 持有刚分配的句柄，锁定失败由 Drop 释放。
        let data = unsafe { (self.lock)(memory.0) };
        if data.is_null() {
            return Err(AllocationFailure::Lock);
        }
        fill(data.cast());
        // SAFETY: 解锁刚锁定的句柄；之后不再使用 data。
        unsafe { (self.unlock)(memory.0) };
        Ok(memory)
    }

    fn owner(&self) -> Option<Self::Owner> {
        let owner = ClipboardOwner::new(self);
        (!owner.0.is_null()).then_some(owner)
    }

    fn open(&self, owner: &Self::Owner) -> bool {
        // SAFETY: owner 是本写入线程创建的不可见窗口。
        unsafe { (self.open)(owner.0) != 0 }
    }

    fn empty(&self) -> bool {
        // SAFETY: 调用者已在本线程打开剪贴板。
        unsafe { (self.empty)() != 0 }
    }

    fn write(&self, format: u32, memory: &mut Self::Memory) -> bool {
        // SAFETY: 调用者已打开剪贴板；句柄内存已填好并解锁。
        if unsafe { (self.write)(format, memory.0) }.is_null() {
            return false;
        }
        // 成功后系统接管内存，Drop 不再释放。
        memory.0 = std::ptr::null_mut();
        true
    }

    fn close(&self) -> bool {
        // SAFETY: 调用者已在本线程打开剪贴板。
        unsafe { (self.close)() != 0 }
    }

    fn png_format(&self) -> u32 {
        const PNG_FORMAT: [u16; 4] = [80, 78, 71, 0];
        // SAFETY: PNG_FORMAT 为静态、NUL 终止的 Windows 格式名。
        unsafe { (self.register_format)(PNG_FORMAT.as_ptr()) }
    }

    fn sequence(&self) -> u32 {
        // SAFETY: 无参数，只查询当前窗口站的剪贴板序列号。
        unsafe { (self.sequence)() }
    }

    fn retry_delay(&self, delay: Duration) {
        (self.wait)(delay);
    }
}

fn clipboard_owner<C: Clipboard>(clipboard: &C) -> Result<C::Owner, String> {
    let started = Instant::now();
    clipboard.owner().ok_or_else(|| {
        tracing::error!(
            component = "snap_ocr",
            event = "ocr_copy_failed",
            stage = "create_clipboard_owner",
            error_type = "window_creation",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "剪贴板所有者窗口创建失败"
        );
        "剪贴板窗口创建失败".into()
    })
}

#[cfg_attr(
    feature = "perf-tracing",
    tracing::instrument(target = "perf", name = "snap_clipboard_copy_text", skip_all)
)]
fn copy_text_to(clipboard: &impl Clipboard, text: &str) -> Result<(), String> {
    let started = Instant::now();
    tracing::info!(
        component = "snap_ocr",
        event = "ocr_copy_started",
        text_bytes = text.len(),
        "开始复制 OCR 结果到剪贴板"
    );
    let wide = protocol::wide(text);
    let size = wide
        .len()
        .checked_mul(2)
        .ok_or_else(|| "文本过长无法复制".to_string())?;
    let mut memory = clipboard
        .allocate(size, |data| {
            // SAFETY: 目标容量为 size，源为同等大小的有效宽字符串切片。
            unsafe { std::ptr::copy_nonoverlapping(wide.as_ptr().cast(), data, size) };
        })
        .map_err(|failure| match failure {
            AllocationFailure::Allocate => {
                tracing::error!(
                    component = "snap_ocr",
                    event = "ocr_copy_failed",
                    stage = "allocate",
                    error_type = "global_alloc",
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "OCR 结果剪贴板内存分配失败"
                );
                "剪贴板内存分配失败"
            }
            AllocationFailure::Lock => {
                tracing::error!(
                    component = "snap_ocr",
                    event = "ocr_copy_failed",
                    stage = "lock",
                    error_type = "global_lock",
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "OCR 结果剪贴板内存访问失败"
                );
                "剪贴板内存访问失败"
            }
        })?;
    // OpenClipboard(NULL) 后 EmptyClipboard 会把 owner 设为 NULL，导致
    // SetClipboardData 失败。使用本线程的不可见 message-only 窗口，不抢焦点。
    let owner = clipboard_owner(clipboard)?;
    if !clipboard.open(&owner) {
        tracing::error!(
            component = "snap_ocr",
            event = "ocr_copy_failed",
            stage = "open_clipboard",
            error_type = "unavailable",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "无法打开剪贴板"
        );
        return Err("剪贴板被其他程序占用".into());
    }
    let copied = clipboard.empty() && clipboard.write(u32::from(CF_UNICODETEXT), &mut memory);
    clipboard.close();
    if !copied {
        tracing::error!(
            component = "snap_ocr",
            event = "ocr_copy_failed",
            stage = "write",
            error_type = "clipboard_write",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "OCR 结果写入剪贴板失败"
        );
        return Err("复制到剪贴板失败".into());
    }
    tracing::info!(
        component = "snap_ocr",
        event = "ocr_copy_completed",
        result = "copied",
        text_bytes = text.len(),
        elapsed_ms = crate::logging::elapsed_ms(started),
        "OCR 结果已复制到剪贴板"
    );
    Ok(())
}

/// 任务开始时记录；发布前再次核对，避免覆盖用户随后复制的内容。
pub(super) fn sequence_number() -> u32 {
    SYSTEM_CLIPBOARD.sequence()
}

pub(super) struct ClipboardMemory(pub(super) HGLOBAL, FreeMemory);

impl Drop for ClipboardMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 非空句柄仍由本函数拥有，未成功移交系统。
            unsafe { (self.1)(self.0) };
        }
    }
}

struct OpenPngClipboard<'a, C: Clipboard>(Option<&'a C>);

impl<C: Clipboard> OpenPngClipboard<'_, C> {
    fn close(&mut self) -> Result<(), String> {
        if self.0.is_some_and(|clipboard| !clipboard.close()) {
            return Err("关闭剪贴板失败，未确认复制完成".into());
        }
        self.0 = None;
        Ok(())
    }
}

impl<C: Clipboard> Drop for OpenPngClipboard<'_, C> {
    fn drop(&mut self) {
        if let Some(clipboard) = self.0 {
            clipboard.close();
        }
    }
}

#[cfg(test)]
pub(super) fn prepare_dib(
    image: &crate::image_copy::CompressedImage,
) -> Result<ClipboardMemory, String> {
    prepare_dib_for(&SYSTEM_CLIPBOARD, image)
}

/// 由最终 PNG 对应的像素构造 24-bit、四字节行对齐、bottom-up 的普通 DIB。
/// 编码和全部内存准备均发生在打开剪贴板之前，不额外解码 PNG 或复制原始截图。
#[cfg_attr(
    feature = "perf-tracing",
    tracing::instrument(
        target = "perf",
        name = "snap_clipboard_prepare_dib",
        skip_all,
        fields(width = image.width, height = image.height)
    )
)]
fn prepare_dib_for<C: Clipboard>(
    clipboard: &C,
    image: &crate::image_copy::CompressedImage,
) -> Result<C::Memory, String> {
    let width = i32::try_from(image.width).map_err(|_| "兼容位图宽度超出范围")?;
    let height = i32::try_from(image.height).map_err(|_| "兼容位图高度超出范围")?;
    let row_bytes = image.width as usize * 3;
    let stride = (row_bytes + 3) & !3;
    let pixel_bytes = stride
        .checked_mul(image.height as usize)
        .and_then(|bytes| u32::try_from(bytes).ok())
        .ok_or("兼容位图大小超出范围")?;
    // DIB 由压缩像素直接写入未初始化内存，必须保证能完整填满每一行。
    if width == 0 || height == 0 || row_bytes * image.height as usize != image.rgb.len() {
        return Err("兼容位图像素数据与尺寸不符".into());
    }
    let header_size = std::mem::size_of::<BITMAPINFOHEADER>();
    let header = BITMAPINFOHEADER {
        biSize: 40,
        biWidth: width,
        biHeight: height,
        biPlanes: 1,
        biBitCount: 24,
        biCompression: BI_RGB,
        biSizeImage: pixel_bytes,
        ..BITMAPINFOHEADER::default()
    };
    clipboard
        .allocate(header_size + pixel_bytes as usize, |data| {
            // SAFETY: 目标容量覆盖完整头部和所有像素，指针只在锁定期间使用。
            unsafe { data.cast::<BITMAPINFOHEADER>().write_unaligned(header) };
            // SAFETY: 像素区域可写但尚未初始化，避免为无用的初始值写入整个缓冲。
            let pixels = unsafe {
                std::slice::from_raw_parts_mut(
                    data.wrapping_add(header_size)
                        .cast::<std::mem::MaybeUninit<u8>>(),
                    pixel_bytes as usize,
                )
            };
            for (rgb, bgr) in image
                .rgb
                .chunks_exact(row_bytes)
                .rev()
                .zip(pixels.chunks_exact_mut(stride))
            {
                for (source, target) in rgb
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(bgr.as_chunks_mut::<3>().0)
                {
                    *target = [source[2], source[1], source[0]].map(std::mem::MaybeUninit::new);
                }
                bgr[row_bytes..].fill(std::mem::MaybeUninit::new(0));
            }
        })
        .map_err(|failure| match failure {
            AllocationFailure::Allocate => "兼容位图剪贴板内存分配失败".into(),
            AllocationFailure::Lock => "兼容位图剪贴板内存访问失败".into(),
        })
}

/// 同时发布最终 PNG 与对应 CF_DIB，支持只识别标准位图的普通图片粘贴端。
/// 最多打开 5 次，相邻失败尝试间隔 20 ms；调用方必须在后台线程执行。
pub(super) fn copy_png(
    image: &crate::image_copy::CompressedImage,
    expected_sequence: u32,
    state: &Mutex<CopyState>,
) -> Result<(), String> {
    copy_png_to(&SYSTEM_CLIPBOARD, image, expected_sequence, state)
}

fn copy_png_to(
    clipboard: &impl Clipboard,
    image: &crate::image_copy::CompressedImage,
    expected_sequence: u32,
    state: &Mutex<CopyState>,
) -> Result<(), String> {
    let started = Instant::now();
    tracing::info!(
        component = "snap_ocr",
        event = "ocr_image_copy_started",
        "开始将截图写入剪贴板"
    );
    let result = copy_png_inner(clipboard, image, expected_sequence, state);
    match &result {
        Ok(()) => tracing::info!(
            component = "snap_ocr",
            event = "ocr_image_copy_completed",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图已写入剪贴板"
        ),
        Err(_) => tracing::warn!(
            component = "snap_ocr",
            event = "ocr_image_copy_failed",
            error_type = "clipboard_write",
            elapsed_ms = crate::logging::elapsed_ms(started),
            "截图写入剪贴板未完成"
        ),
    }
    result
}

fn copy_png_inner(
    clipboard: &impl Clipboard,
    image: &crate::image_copy::CompressedImage,
    expected_sequence: u32,
    state: &Mutex<CopyState>,
) -> Result<(), String> {
    const ATTEMPTS: usize = 5;
    const RETRY_DELAY: Duration = Duration::from_millis(20);
    let png = &image.png;
    // 仅记录尺寸和字节数，PNG 内容及识别正文均不进入性能数据。
    #[cfg(feature = "perf-tracing")]
    let png_prepare_perf_guard = tracing::info_span!(
        target: "perf",
        "snap_clipboard_prepare_png",
        encoded_bytes = png.len()
    )
    .entered();

    let format = clipboard.png_format();
    if format == 0 {
        return Err("PNG 剪贴板格式注册失败".into());
    }
    let mut memory = clipboard
        .allocate(png.len(), |data| {
            // SAFETY: 目标容量为 png.len()，源切片在复制期间有效且不重叠。
            unsafe { std::ptr::copy_nonoverlapping(png.as_ptr(), data, png.len()) };
        })
        .map_err(|failure| match failure {
            AllocationFailure::Allocate => "图片剪贴板内存分配失败",
            AllocationFailure::Lock => "图片剪贴板内存访问失败",
        })?;
    #[cfg(feature = "perf-tracing")]
    drop(png_prepare_perf_guard);
    let mut dib = prepare_dib_for(clipboard, image)?;
    let owner = clipboard_owner(clipboard)?;
    #[cfg(feature = "perf-tracing")]
    let open_perf_guard = tracing::info_span!(
        target: "perf",
        "snap_clipboard_open_retry",
        max_attempts = ATTEMPTS,
        attempts = tracing::field::Empty
    )
    .entered();

    for attempt in 0..ATTEMPTS {
        #[cfg(feature = "perf-tracing")]
        tracing::Span::current().record("attempts", attempt + 1);
        {
            let current = state
                .lock()
                .map_err(|_| "图片复制任务已失效，未复制".to_string())?;
            publish_state_error(*current, clipboard.sequence(), expected_sequence)?;
        }
        if !clipboard.open(&owner) {
            if attempt + 1 < ATTEMPTS {
                clipboard.retry_delay(RETRY_DELAY);
            }
            continue;
        }
        #[cfg(feature = "perf-tracing")]
        drop(open_perf_guard);
        // 发布区间包含最终状态复核、清空、两种格式移交与关闭；重试等待单独统计。
        jchtools_foundation::perf::perf_span!("snap_clipboard_publish");
        let mut opened = OpenPngClipboard(Some(clipboard));
        // 与取消/失效共用同一把锁，直到最终发布结束；窗口打开后再次检查序列号，
        // 此时其他线程/进程不能在检查与 EmptyClipboard 之间插入新内容。
        let mut current = state
            .lock()
            .map_err(|_| "图片复制任务已失效，未复制".to_string())?;
        publish_state_error(*current, clipboard.sequence(), expected_sequence)?;
        if !clipboard.empty() {
            return Err("清空剪贴板失败，图片未复制".into());
        }
        let png_written = {
            jchtools_foundation::perf::perf_span!("snap_clipboard_publish_png");
            clipboard.write(format, &mut memory)
        };
        if !png_written {
            return Err("PNG 写入剪贴板失败，图片未复制".into());
        }
        // 系统已接管 PNG；即使关闭失败，取消也不能撤销已经发生的发布。
        *current = CopyState::Published;
        let dib_written = {
            jchtools_foundation::perf::perf_span!("snap_clipboard_publish_dib");
            clipboard.write(u32::from(CF_DIB), &mut dib)
        };
        if !dib_written {
            return Err("标准图片格式写入剪贴板失败，复制未完成".into());
        }
        opened.close()?;
        return Ok(());
    }
    Err("剪贴板被其他程序占用，已尝试 5 次，图片未复制".into())
}

/// 发布前状态复核：任务必须仍 Active 且剪贴板序列号未变。
pub(super) fn publish_state_error(
    state: CopyState,
    current_sequence: u32,
    expected_sequence: u32,
) -> Result<(), String> {
    if !matches!(state, CopyState::Active) {
        return Err("图片复制任务已取消或失效，未复制".into());
    }
    if current_sequence != expected_sequence {
        return Err("剪贴板已有新内容，本次截图已失效，未复制".into());
    }
    Ok(())
}

pub(super) fn gui_process_alive(pid: u32) -> bool {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };
    gui_process_alive_with(
        pid,
        |pid| {
            // SAFETY: 只查询进程是否已终止；成功返回的句柄由 OwnedHandle 独占。
            let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if raw.is_null() {
                Err(std::io::Error::last_os_error())
            } else {
                // SAFETY: 非空的进程句柄仅转交一次。
                Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
            }
        },
        |handle| {
            // SAFETY: 借用的进程句柄在查询期间有效；不等待进程结束。
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) }
        },
        std::io::Error::last_os_error,
    )
}

// 只有确知进程已结束才移除其忙态；无权查询不等于进程已经退出。
fn gui_process_alive_with<H>(
    pid: u32,
    open: impl FnOnce(u32) -> std::io::Result<H>,
    wait: impl FnOnce(&H) -> u32,
    last_error: impl FnOnce() -> std::io::Error,
) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT};
    let started = std::time::Instant::now();
    tracing::debug!(event = "gui_liveness_requested", pid, "更新前查询前台进程");
    let (alive, stage, code) = match open(pid) {
        Ok(handle) => match wait(&handle) {
            WAIT_OBJECT_0 => (false, "exited", None),
            WAIT_TIMEOUT => (true, "running", None),
            _ => (true, "WaitForSingleObject", last_error().raw_os_error()),
        },
        Err(error) => {
            let code = error.raw_os_error();
            (
                code != i32::try_from(ERROR_INVALID_PARAMETER).ok(),
                "OpenProcess",
                code,
            )
        }
    };
    tracing::debug!(
        event = "gui_liveness_checked",
        pid,
        stage,
        error_code = code,
        keep_task = alive,
        elapsed_ms = crate::logging::elapsed_ms(started),
        "前台进程查询结束"
    );
    alive
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::service::tray::observed_trace::observe;
    use std::cell::{Cell, RefCell};
    use std::sync::Arc;

    #[test]
    fn update_keeps_a_busy_gui_until_termination_is_confirmed() {
        use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
        for (result, keep) in [
            (WAIT_OBJECT_0, false),
            (WAIT_TIMEOUT, true),
            (WAIT_FAILED, true),
        ] {
            assert_eq!(
                gui_process_alive_with(
                    37,
                    |_| Ok(()),
                    |_| result,
                    || std::io::Error::from_raw_os_error(6)
                ),
                keep,
            );
        }
        for (code, keep) in [(87, false), (5, true)] {
            assert_eq!(
                gui_process_alive_with::<()>(
                    37,
                    |_| Err(std::io::Error::from_raw_os_error(code)),
                    |_| panic!("打开失败不能查询句柄"),
                    || panic!("应保留打开错误")
                ),
                keep,
            );
        }
    }

    const PNG: u32 = 0xc123;
    const DIB: u32 = CF_DIB as u32;

    thread_local! {
        static WINDOWS: NativeBoundary = NativeBoundary::default();
    }

    #[derive(Default)]
    struct NativeBoundary {
        allocations: RefCell<std::collections::HashMap<HGLOBAL, usize>>,
        bad_release: Cell<bool>,
        owner: Cell<Option<HWND>>,
        owner_busy: Cell<bool>,
        opened: Cell<bool>,
        busy: Cell<bool>,
        reject: Cell<Option<u32>>,
        allocation_fails: Cell<bool>,
        lock_fails: Cell<bool>,
        content: RefCell<Vec<(u32, Vec<u8>)>>,
    }

    unsafe extern "system" fn create_owner(
        _: u32,
        _: *const u16,
        title: *const u16,
        style: u32,
        _: i32,
        _: i32,
        _: i32,
        _: i32,
        parent: HWND,
        _: HMENU,
        _: HINSTANCE,
        _: *const std::ffi::c_void,
    ) -> HWND {
        WINDOWS.with(|os| {
            if parent != HWND_MESSAGE || style != 0 || !title.is_null() || os.owner_busy.get() {
                return std::ptr::null_mut();
            }
            let hwnd = std::ptr::dangling_mut();
            os.owner.set(Some(hwnd));
            hwnd
        })
    }

    unsafe extern "system" fn destroy_owner(hwnd: HWND) -> i32 {
        WINDOWS.with(|os| {
            if os.owner.take() != Some(hwnd) || os.opened.get() {
                os.bad_release.set(true);
                return 0;
            }
            1
        })
    }

    unsafe extern "system" fn allocate_memory(flags: u32, size: usize) -> HGLOBAL {
        WINDOWS.with(|os| {
            if flags != GMEM_MOVEABLE || os.allocation_fails.get() {
                return std::ptr::null_mut();
            }
            // SAFETY: 专用于当前单测的进程内存，不访问系统剪贴板。
            let handle = unsafe { GlobalAlloc(flags, size) };
            if !handle.is_null() {
                let _ = os.allocations.borrow_mut().insert(handle, size);
            }
            handle
        })
    }

    unsafe extern "system" fn lock_memory(handle: HGLOBAL) -> *mut std::ffi::c_void {
        WINDOWS.with(|os| {
            if os.lock_fails.get() {
                return std::ptr::null_mut();
            }
            // SAFETY: 句柄来自本测试的 GlobalAlloc，所有权未转移。
            unsafe { GlobalLock(handle) }
        })
    }

    unsafe extern "system" fn free_memory(handle: HGLOBAL) -> HGLOBAL {
        WINDOWS.with(|os| {
            if os.allocations.borrow_mut().remove(&handle).is_none() {
                os.bad_release.set(true);
                return handle;
            }
            // SAFETY: 从活动分配集合取走，当前单测独占释放一次。
            unsafe { GlobalFree(handle) }
        })
    }

    unsafe extern "system" fn open_clipboard(owner: HWND) -> i32 {
        WINDOWS.with(|os| {
            if owner.is_null() || Some(owner) != os.owner.get() || os.busy.replace(false) {
                return 0;
            }
            os.opened.set(true);
            1
        })
    }

    unsafe extern "system" fn empty_clipboard() -> i32 {
        WINDOWS.with(|os| {
            if !os.opened.get() {
                return 0;
            }
            os.content.borrow_mut().clear();
            1
        })
    }

    unsafe extern "system" fn write_clipboard(format: u32, memory: HGLOBAL) -> HGLOBAL {
        WINDOWS.with(|os| {
            if !os.opened.get() || os.reject.get() == Some(format) {
                return std::ptr::null_mut();
            }
            let Some(size) = os.allocations.borrow().get(&memory).copied() else {
                return std::ptr::null_mut();
            };
            // SAFETY: 句柄仍归调用者所有，此处只读取要接收的内容。
            let data = unsafe { GlobalLock(memory) };
            if data.is_null() {
                return std::ptr::null_mut();
            }
            // SAFETY: data 锁定了 size 字节，复制后立即解锁。
            let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size) }.to_vec();
            // SAFETY: 对应上方成功的 GlobalLock。
            unsafe { GlobalUnlock(memory) };
            os.content.borrow_mut().push((format, bytes));
            // SAFETY: 发布成功，替身接管并释放，只保留提交的数据。
            unsafe { free_memory(memory) };
            memory
        })
    }

    unsafe extern "system" fn close_clipboard() -> i32 {
        WINDOWS.with(|os| i32::from(os.opened.replace(false)))
    }

    unsafe extern "system" fn png_format(name: *const u16) -> u32 {
        // SAFETY: 这里只接收产品传入的固定宽字符串格式名。
        if unsafe { std::slice::from_raw_parts(name, 4) } == [80, 78, 71, 0] {
            PNG
        } else {
            0
        }
    }

    unsafe extern "system" fn sequence() -> u32 {
        23
    }

    const CLIPBOARD: ClipboardApi = ClipboardApi {
        create_window: create_owner,
        destroy_window: destroy_owner,
        allocate: allocate_memory,
        lock: lock_memory,
        unlock: GlobalUnlock,
        free: free_memory,
        open: open_clipboard,
        empty: empty_clipboard,
        write: write_clipboard,
        close: close_clipboard,
        register_format: png_format,
        sequence,
        wait: |_| {},
    };

    fn assert_resources_released(os: &NativeBoundary) {
        assert!(os.owner.get().is_none(), "不得遗留所有者窗口");
        assert!(!os.opened.get(), "不得一直占用剪贴板");
        assert!(
            os.allocations.borrow().is_empty(),
            "不得泄漏未移交系统的内存"
        );
        assert!(!os.bad_release.get(), "不得重复释放已移交系统的内存");
    }

    #[test]
    fn partial_native_publication_transfers_only_png_and_releases_all_local_resources() {
        let image = image();
        WINDOWS.with(|os| {
            let state = Mutex::new(CopyState::Active);
            os.reject.set(Some(DIB));
            os.busy.set(true);
            assert_eq!(
                copy_png_to(&CLIPBOARD, &image, 23, &state),
                Err("标准图片格式写入剪贴板失败，复制未完成".into())
            );
            assert_eq!(*state.lock().unwrap(), CopyState::Published);
            assert_eq!(*os.content.borrow(), [(PNG, image.png)]);
            assert_resources_released(os);
        });
    }

    #[test]
    fn native_preparation_failure_keeps_prior_text_and_releases_memory() {
        WINDOWS.with(|os| {
            assert_eq!(copy_text_to(&CLIPBOARD, "原文"), Ok(()));
            let previous = os.content.borrow().clone();
            os.allocation_fails.set(true);
            assert_eq!(
                copy_text_to(&CLIPBOARD, "分配失败"),
                Err("剪贴板内存分配失败".into())
            );
            os.allocation_fails.set(false);
            os.lock_fails.set(true);
            assert_eq!(
                copy_text_to(&CLIPBOARD, "锁定失败"),
                Err("剪贴板内存访问失败".into())
            );
            os.lock_fails.set(false);
            os.owner_busy.set(true);
            assert_eq!(
                copy_text_to(&CLIPBOARD, "创建窗口失败"),
                Err("剪贴板窗口创建失败".into())
            );
            assert_eq!(*os.content.borrow(), previous);
            assert_resources_released(os);
        });
    }

    #[derive(Default)]
    struct MemoryClipboard {
        content: RefCell<Vec<(u32, Vec<u8>)>>,
        busy: Cell<usize>,
        attempts: Cell<usize>,
        delays: RefCell<Vec<Duration>>,
        sequence: Cell<u32>,
        sequence_on_open: Option<u32>,
        on_open: RefCell<Option<Box<dyn FnOnce()>>>,
        opened: Cell<bool>,
        allocate_count: Cell<usize>,
        allocation_failure: Option<(usize, AllocationFailure)>,
        format_unavailable: bool,
        owner_unavailable: bool,
        empty_unavailable: bool,
        reject_format: Option<u32>,
        fail_close_once: Cell<bool>,
    }

    impl Clipboard for MemoryClipboard {
        type Memory = Vec<u8>;
        type Owner = ();

        fn allocate(
            &self,
            size: usize,
            fill: impl FnOnce(*mut u8),
        ) -> Result<Vec<u8>, AllocationFailure> {
            let call = self.allocate_count.get();
            self.allocate_count.set(call + 1);
            if let Some((_, error)) = self.allocation_failure.filter(|(n, _)| *n == call) {
                return Err(error);
            }
            let mut memory = vec![0xa5; size];
            fill(memory.as_mut_ptr());
            Ok(memory)
        }

        fn owner(&self) -> Option<()> {
            (!self.owner_unavailable).then_some(())
        }

        fn open(&self, _: &()) -> bool {
            self.attempts.set(self.attempts.get() + 1);
            if self.busy.get() > 0 {
                self.busy.set(self.busy.get() - 1);
                return false;
            }
            self.opened.set(true);
            if let Some(on_open) = self.on_open.take() {
                on_open();
            }
            if let Some(sequence) = self.sequence_on_open {
                self.sequence.set(sequence);
            }
            true
        }

        fn empty(&self) -> bool {
            if !self.opened.get() || self.empty_unavailable {
                return false;
            }
            self.content.borrow_mut().clear();
            true
        }

        fn write(&self, format: u32, memory: &mut Vec<u8>) -> bool {
            if !self.opened.get() || self.reject_format == Some(format) {
                return false;
            }
            self.content
                .borrow_mut()
                .push((format, std::mem::take(memory)));
            true
        }

        fn close(&self) -> bool {
            if self.fail_close_once.replace(false) {
                return false;
            }
            self.opened.replace(false)
        }

        fn png_format(&self) -> u32 {
            if self.format_unavailable {
                0
            } else {
                PNG
            }
        }

        fn sequence(&self) -> u32 {
            self.sequence.get()
        }

        fn retry_delay(&self, delay: Duration) {
            self.delays.borrow_mut().push(delay);
        }
    }

    fn image() -> crate::image_copy::CompressedImage {
        crate::image_copy::CompressedImage {
            png: vec![0x89, b'P', b'N', b'G', 0xff],
            width: 1,
            height: 2,
            rgb: vec![11, 22, 33, 44, 55, 66],
        }
    }

    #[test]
    fn ocr_copy_diagnostics_report_the_failure_stage_but_never_the_recognized_text() {
        let secret = "sensitive-ocr-result";
        let (result, events) = observe(|| copy_text_to(&MemoryClipboard::default(), secret));
        assert_eq!(result, Ok(()));
        let completed = events
            .iter()
            .find(|event| event.field("event") == Some("ocr_copy_completed"))
            .unwrap();
        assert_eq!(completed.field("result"), Some("copied"));
        assert_eq!(
            completed.field("text_bytes"),
            Some(secret.len().to_string().as_str())
        );
        assert!(completed.field("elapsed_ms").is_some());
        assert!(events
            .iter()
            .all(|event| event.fields.values().all(|value| !value.contains(secret))));
        #[cfg(feature = "perf-tracing")]
        {
            let span = events
                .iter()
                .find(|event| event.name == "snap_clipboard_copy_text")
                .unwrap();
            assert!(
                span.fields.is_empty(),
                "性能 span 不得记录识别结果或外部资源"
            );
        }

        for (clipboard, expected_stage) in [
            (
                MemoryClipboard {
                    owner_unavailable: true,
                    ..MemoryClipboard::default()
                },
                "create_clipboard_owner",
            ),
            (
                MemoryClipboard {
                    allocation_failure: Some((0, AllocationFailure::Allocate)),
                    ..MemoryClipboard::default()
                },
                "allocate",
            ),
            (
                MemoryClipboard {
                    allocation_failure: Some((0, AllocationFailure::Lock)),
                    ..MemoryClipboard::default()
                },
                "lock",
            ),
            (
                MemoryClipboard {
                    busy: Cell::new(1),
                    ..MemoryClipboard::default()
                },
                "open_clipboard",
            ),
            (
                MemoryClipboard {
                    reject_format: Some(u32::from(CF_UNICODETEXT)),
                    ..MemoryClipboard::default()
                },
                "write",
            ),
        ] {
            let (result, events) = observe(|| copy_text_to(&clipboard, secret));
            assert!(result.is_err());
            let failure = events
                .iter()
                .find(|event| event.field("event") == Some("ocr_copy_failed"))
                .unwrap();
            assert_eq!(failure.field("stage"), Some(expected_stage));
            assert!(failure.field("elapsed_ms").is_some());
            assert!(events
                .iter()
                .all(|event| event.fields.values().all(|value| !value.contains(secret))));
            assert!(!events
                .iter()
                .any(|event| event.field("event") == Some("ocr_copy_completed")));
        }
    }

    #[test]
    fn png_diagnostics_distinguish_a_confirmed_publication_from_failed_close() {
        let payload = b"private-image-bytes";
        let mut image = image();
        image.png = payload.to_vec();
        for close_fails in [false, true] {
            let clipboard = MemoryClipboard {
                fail_close_once: Cell::new(close_fails),
                ..MemoryClipboard::default()
            };
            let state = Mutex::new(CopyState::Active);
            let (result, events) = observe(|| copy_png_to(&clipboard, &image, 0, &state));
            assert_eq!(result.is_err(), close_fails);
            assert_eq!(*state.lock().unwrap(), CopyState::Published);
            let (expected, forbidden) = if close_fails {
                ("ocr_image_copy_failed", "ocr_image_copy_completed")
            } else {
                ("ocr_image_copy_completed", "ocr_image_copy_failed")
            };
            assert!(events
                .iter()
                .any(|event| event.field("event") == Some(expected)
                    && event.field("elapsed_ms").is_some()));
            assert!(!events
                .iter()
                .any(|event| event.field("event") == Some(forbidden)));
            let bytes = format!("{payload:?}");
            assert!(events.iter().all(|event| {
                event
                    .fields
                    .values()
                    .all(|value| !value.contains("private-image-bytes") && !value.contains(&bytes))
            }));
            #[cfg(feature = "perf-tracing")]
            {
                let prepare = events
                    .iter()
                    .find(|event| event.name == "snap_clipboard_prepare_png")
                    .unwrap();
                assert_eq!(
                    prepare.field("encoded_bytes"),
                    Some(payload.len().to_string().as_str())
                );
            }
        }
    }

    fn poison_state(state: &Mutex<CopyState>) {
        let _ = std::panic::catch_unwind(|| {
            let _guard = state.lock().unwrap();
            panic!("截图任务在持锁时异常退出");
        });
    }

    #[test]
    fn invalidated_task_never_replaces_user_clipboard_even_after_open() {
        for poison_after_open in [false, true] {
            let state = Arc::new(Mutex::new(CopyState::Active));
            let previous = vec![(u32::from(CF_UNICODETEXT), vec![40, 0, 0, 0])];
            let clipboard = MemoryClipboard {
                content: RefCell::new(previous.clone()),
                ..MemoryClipboard::default()
            };
            if poison_after_open {
                let state_for_callback = state.clone();
                let _ = clipboard
                    .on_open
                    .replace(Some(Box::new(move || poison_state(&state_for_callback))));
            } else {
                poison_state(&state);
            }
            assert_eq!(
                copy_png_to(&clipboard, &image(), 0, &state),
                Err("图片复制任务已失效，未复制".into())
            );
            assert_eq!(*clipboard.content.borrow(), previous);
            assert!(
                !clipboard.opened.get(),
                "失败时必须让其他应用重新取得剪贴板"
            );
            assert_eq!(clipboard.attempts.get(), usize::from(poison_after_open));
        }
    }

    #[test]
    fn text_replaces_previous_formats_with_nul_terminated_utf16() {
        let clipboard = MemoryClipboard {
            content: RefCell::new(vec![(PNG, vec![1, 2, 3])]),
            ..MemoryClipboard::default()
        };
        assert_eq!(copy_text_to(&clipboard, "截图😀"), Ok(()));
        let expected: Vec<_> = "截图😀\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(
            *clipboard.content.borrow(),
            [(u32::from(CF_UNICODETEXT), expected)]
        );
        assert!(!clipboard.opened.get(), "完成后让其他程序可读");
    }

    #[test]
    fn text_open_or_empty_failure_does_not_discard_existing_user_content() {
        for (clipboard, message) in [
            (
                MemoryClipboard {
                    owner_unavailable: true,
                    ..MemoryClipboard::default()
                },
                "窗口创建失败",
            ),
            (
                MemoryClipboard {
                    busy: Cell::new(1),
                    ..MemoryClipboard::default()
                },
                "被其他程序占用",
            ),
            (
                MemoryClipboard {
                    empty_unavailable: true,
                    ..MemoryClipboard::default()
                },
                "复制到剪贴板失败",
            ),
        ] {
            let existing = vec![(PNG, vec![161])];
            clipboard.content.replace(existing.clone());
            assert!(copy_text_to(&clipboard, "识别结果")
                .unwrap_err()
                .contains(message));
            assert_eq!(*clipboard.content.borrow(), existing);
            assert!(!clipboard.opened.get());
        }
        let clipboard = MemoryClipboard {
            reject_format: Some(u32::from(CF_UNICODETEXT)),
            ..MemoryClipboard::default()
        };
        assert_eq!(
            copy_text_to(&clipboard, "识别结果").unwrap_err(),
            "复制到剪贴板失败"
        );
        assert!(!clipboard.opened.get());
    }

    #[test]
    fn malformed_bitmap_is_rejected_before_clearing_the_clipboard() {
        for (width, height, rgb) in [
            (0, 2, vec![]),
            (1, 0, vec![]),
            (1, 2, vec![11, 22, 33]),
            (1, 1, vec![11, 22, 33, 44, 55, 66]),
        ] {
            let image = crate::image_copy::CompressedImage {
                width,
                height,
                rgb,
                ..image()
            };
            let current = vec![(u32::from(CF_UNICODETEXT), vec![42, 0, 0, 0])];
            let clipboard = MemoryClipboard {
                content: RefCell::new(current.clone()),
                ..MemoryClipboard::default()
            };
            let state = Mutex::new(CopyState::Active);
            assert_eq!(
                copy_png_to(&clipboard, &image, 0, &state),
                Err("兼容位图像素数据与尺寸不符".into())
            );
            assert_eq!(*clipboard.content.borrow(), current);
            assert_eq!(*state.lock().unwrap(), CopyState::Active);
            assert_eq!(clipboard.attempts.get(), 0);
        }
    }

    #[test]
    fn both_formats_are_published_after_a_bounded_busy_retry() {
        let clipboard = MemoryClipboard {
            busy: Cell::new(2),
            ..MemoryClipboard::default()
        };
        let state = Mutex::new(CopyState::Active);
        let image = image();
        assert_eq!(copy_png_to(&clipboard, &image, 0, &state), Ok(()));
        assert!(matches!(*state.lock().unwrap(), CopyState::Published));
        assert_eq!(*clipboard.delays.borrow(), [Duration::from_millis(20); 2]);
        let content = clipboard.content.borrow();
        assert_eq!(content[0], (PNG, image.png));
        assert_eq!(content[1].0, DIB);
        assert_eq!(&content[1].1[40..], &[66, 55, 44, 0, 33, 22, 11, 0]);
        assert!(!clipboard.opened.get());
    }

    #[test]
    fn attempts_stop_at_five_and_preflight_rejects_cancelled_tasks() {
        let clipboard = MemoryClipboard {
            busy: Cell::new(5),
            ..MemoryClipboard::default()
        };
        let state = Mutex::new(CopyState::Active);
        assert!(copy_png_to(&clipboard, &image(), 0, &state)
            .unwrap_err()
            .contains("已尝试 5 次"));
        assert_eq!(clipboard.attempts.get(), 5);
        assert_eq!(*clipboard.delays.borrow(), [Duration::from_millis(20); 4]);
        *state.lock().unwrap() = CopyState::Cancelled;
        assert!(copy_png_to(&clipboard, &image(), 0, &state)
            .unwrap_err()
            .contains("取消"));
        assert_eq!(clipboard.attempts.get(), 5);
    }

    #[test]
    fn clipboard_change_during_open_preserves_newer_data() {
        let clipboard = MemoryClipboard {
            sequence_on_open: Some(1),
            content: RefCell::new(vec![(13, vec![0x55])]),
            ..MemoryClipboard::default()
        };
        let state = Mutex::new(CopyState::Active);
        assert!(copy_png_to(&clipboard, &image(), 0, &state)
            .unwrap_err()
            .contains("已有新内容"));
        assert_eq!(*clipboard.content.borrow(), [(13, vec![0x55])]);
        assert!(matches!(*state.lock().unwrap(), CopyState::Active));
        assert!(!clipboard.opened.get());
    }

    #[test]
    fn publication_is_irreversible_only_after_png_transfer() {
        for (clipboard, expected_error, published, formats) in [
            (
                MemoryClipboard {
                    empty_unavailable: true,
                    ..MemoryClipboard::default()
                },
                "清空剪贴板失败",
                false,
                vec![],
            ),
            (
                MemoryClipboard {
                    reject_format: Some(PNG),
                    ..MemoryClipboard::default()
                },
                "PNG 写入剪贴板失败",
                false,
                vec![],
            ),
            (
                MemoryClipboard {
                    reject_format: Some(DIB),
                    ..MemoryClipboard::default()
                },
                "标准图片格式写入剪贴板失败",
                true,
                vec![PNG],
            ),
            (
                MemoryClipboard {
                    fail_close_once: Cell::new(true),
                    ..MemoryClipboard::default()
                },
                "关闭剪贴板失败",
                true,
                vec![PNG, DIB],
            ),
        ] {
            let state = Mutex::new(CopyState::Active);
            assert!(copy_png_to(&clipboard, &image(), 0, &state)
                .unwrap_err()
                .contains(expected_error));
            assert_eq!(
                matches!(*state.lock().unwrap(), CopyState::Published),
                published
            );
            assert_eq!(
                clipboard
                    .content
                    .borrow()
                    .iter()
                    .map(|(format, _)| *format)
                    .collect::<Vec<_>>(),
                formats
            );
            assert!(!clipboard.opened.get());
        }
    }

    #[test]
    fn preparation_failures_never_open_or_clear_the_clipboard() {
        let clipboard = MemoryClipboard {
            format_unavailable: true,
            ..MemoryClipboard::default()
        };
        let state = Mutex::new(CopyState::Active);
        assert!(copy_png_to(&clipboard, &image(), 0, &state)
            .unwrap_err()
            .contains("格式注册失败"));
        assert_eq!(clipboard.attempts.get(), 0);
        for call in 0..=1 {
            for lock_failure in [false, true] {
                let clipboard = MemoryClipboard {
                    allocation_failure: Some((
                        call,
                        if lock_failure {
                            AllocationFailure::Lock
                        } else {
                            AllocationFailure::Allocate
                        },
                    )),
                    ..MemoryClipboard::default()
                };
                let expected = match (call, lock_failure) {
                    (0, false) => "图片剪贴板内存分配失败",
                    (0, true) => "图片剪贴板内存访问失败",
                    (_, false) => "兼容位图剪贴板内存分配失败",
                    (_, true) => "兼容位图剪贴板内存访问失败",
                };
                assert_eq!(
                    copy_png_to(&clipboard, &image(), 0, &state).unwrap_err(),
                    expected
                );
                assert_eq!(clipboard.attempts.get(), 0);
            }
        }
        for (failure, expected) in [
            (AllocationFailure::Allocate, "剪贴板内存分配失败"),
            (AllocationFailure::Lock, "剪贴板内存访问失败"),
        ] {
            let clipboard = MemoryClipboard {
                allocation_failure: Some((0, failure)),
                ..MemoryClipboard::default()
            };
            assert_eq!(copy_text_to(&clipboard, "text").unwrap_err(), expected);
            assert_eq!(clipboard.attempts.get(), 0);
        }
    }
}
