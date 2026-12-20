//! 鼠标所在显示器的物理像素 GDI 截图与冻结框选（O-17/O-18）。
//! 不写临时图片；全部 GDI 和窗口句柄在本次调用结束时释放。

#![cfg(windows)]

use std::ffi::c_void;
use std::io::Cursor;
use std::mem::size_of;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    GetMonitorInfoW, MonitorFromPoint, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, GDI_ERROR, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, SRCCOPY,
};
use windows_sys::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

mod hide;
mod overlay;

use hide::hide_application_windows;
#[cfg(test)]
use overlay::completed_selection;
pub use overlay::{cancel_selection, select, SelectedImage};

/// GDI SelectObject 摘下旧对象的成败判定（S9-10）：失败返回空句柄或
/// HGDI_ERROR(-1)，两种都要判——只判 is_null 会漏 HGDI_ERROR，把失败位图
/// 选入当作成功继续绘制。主截图路径与遮罩路径同口径使用本函数。
fn gdi_replaced_ok(old: HGDIOBJ) -> bool {
    !old.is_null() && old as isize != GDI_ERROR as isize
}

/// 已登记的主程序完整映像路径（S9-11）：截图期间按完整进程路径比对，只
/// 隐藏属于本安装的主程序窗口；launcher.json 更新（attach-main-exe）时由
/// 服务侧刷新。None 表示未登记——此时不按名字隐藏主程序窗口，宁可少隐藏
/// 也不误隐藏用户另装的实例/同名进程。
static MAIN_EXE_IMAGE: Mutex<Option<String>> = Mutex::new(None);

/// 登记主程序完整路径（服务启动与 attach-main-exe 时调用）。
pub fn register_main_exe(path: Option<&Path>) {
    register_image_path(&MAIN_EXE_IMAGE, path);
}

fn register_image_path(slot: &Mutex<Option<String>>, path: Option<&Path>) {
    let mut slot = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = path.map(|p| p.to_string_lossy().into_owned());
}

/// QueryFullProcessImageNameW 与已登记路径可能采用不同的扩展路径前缀。
fn image_key(path: &str) -> &str {
    path.trim_start_matches(r"\\?\")
}

/// S9-11：候选窗口的进程映像是否属于已登记的本安装主程序（完整路径相等；
/// basename 撞名的其他实例不隐藏）。
fn image_belongs_to_main(image: &str, main_exe: Option<&str>) -> bool {
    main_exe.is_some_and(|main| image_key(image).eq_ignore_ascii_case(image_key(main)))
}

/// BGR 交错的 8bit 图像（H×W×3 行主序）：冻结框选的裁剪产物，经内存 PNG
/// 编码交给 Xberg 推理子进程（O-29：字节只驻内存，不落盘）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgrImage {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

impl BgrImage {
    /// 由现有缓冲构造，校验 `data.len() == width * height * 3`。
    ///
    /// # Errors
    /// 长度不符或尺寸乘积溢出时返回错误。
    pub fn from_vec(width: usize, height: usize, data: Vec<u8>) -> Result<Self, String> {
        let expected = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(3));
        if expected != Some(data.len()) {
            return Err("图像缓冲长度与宽高不符".into());
        }
        Ok(Self {
            width,
            height,
            data,
        })
    }

    /// 图宽（像素）。
    #[must_use]
    pub fn width(&self) -> usize {
        self.width
    }

    /// 图高（像素）。
    #[must_use]
    pub fn height(&self) -> usize {
        self.height
    }

    /// 只读访问 BGR 像素；图片复制不改变供 OCR 使用的原始缓冲。
    #[must_use]
    pub(crate) fn bgr_pixels(&self) -> &[u8] {
        &self.data
    }

    /// 编码为 PNG 字节（全内存完成）。
    ///
    /// # Errors
    /// 宽高超出 PNG 上限或编码器失败。
    #[cfg_attr(
        feature = "perf-tracing",
        tracing::instrument(
            target = "perf",
            name = "snap_ocr_png_encode",
            skip_all,
            fields(width = self.width, height = self.height, encoded_bytes = tracing::field::Empty)
        )
    )]
    pub fn png_bytes(&self) -> Result<Vec<u8>, String> {
        let width = u32::try_from(self.width).map_err(|_| "图像宽度超出 PNG 上限".to_string())?;
        let height = u32::try_from(self.height).map_err(|_| "图像高度超出 PNG 上限".to_string())?;
        // BGR → RGB：交换每像素首尾通道，其余字节不动。
        let rgb = {
            jchtools_foundation::perf::perf_span!("snap_bgr_to_rgb");
            let mut rgb = self.data.clone();
            for pixel in rgb.as_chunks_mut::<3>().0 {
                pixel.swap(0, 2);
            }
            rgb
        };
        let image = image::RgbImage::from_vec(width, height, rgb)
            .ok_or_else(|| "图像缓冲与尺寸不符".to_string())?;
        let mut png = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|error| format!("截图 PNG 编码失败：{error}"))?;
        #[cfg(feature = "perf-tracing")]
        tracing::Span::current().record("encoded_bytes", png.len());
        Ok(png)
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
fn error(step: &str) -> String {
    format!("截图失败：{step}")
}

fn os_error(api: &'static str, step: &str, error: &std::io::Error) -> String {
    tracing::error!(
        event = "ocr_capture_native_failed",
        stage = api,
        error_type = ?error.kind(),
        error_code = error.raw_os_error(),
        "截图系统调用失败"
    );
    self::error(step)
}

/// 只拒绝没有完整 BGRA 像素的缓冲；全黑画面本身是合法截图内容。
fn capture_pixels_are_unusable(pixels: &[u8]) -> bool {
    pixels.is_empty() || !pixels.len().is_multiple_of(4)
}

/// 将 Win32 消息循环结果映射为继续、正常退出或截图链路故障。
fn interpret_message_result(code: i32) -> Result<bool, String> {
    match code.cmp(&0) {
        std::cmp::Ordering::Less => Err(error("框选消息循环失败")),
        std::cmp::Ordering::Equal => Ok(false),
        std::cmp::Ordering::Greater => Ok(true),
    }
}

/// 冻结的显示器画面；工作区坐标为物理虚拟桌面像素。
pub struct CaptureFrame {
    pub width: usize,
    pub height: usize,
    pub origin: (i32, i32),
    pub work: (i32, i32, i32, i32),
    bgra: Vec<u8>,
}

/// 创建截图窗口前核对 manifest 生效，避免以错误的 DPI 坐标捕获或框选。
pub fn verify_per_monitor_v2() -> Result<(), String> {
    // SAFETY: 查询当前线程的 DPI 感知上下文，不传指针。
    let context = unsafe { GetThreadDpiAwarenessContext() };
    // SAFETY: 参数为系统返回的 DPI 上下文与预定义 DPI 上下文。
    let matches = unsafe {
        AreDpiAwarenessContextsEqual(context, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0
    };
    check_dpi(matches)
}

fn check_dpi(matches: bool) -> Result<(), String> {
    if !matches {
        return Err(error("未启用逐显示器 DPI 感知"));
    }
    Ok(())
}

/// 从鼠标所在屏幕取得无鼠标指针的物理像素；系统 API 失败时返回捕获错误。
pub fn capture() -> Result<CaptureFrame, String> {
    capture_with(
        || monitor_info(&WINDOWS_DISPLAY),
        hide_application_windows,
        || {
            // SAFETY: 无参数，仅等待桌面合成呈现一帧。
            unsafe { DwmFlush() }
        },
        &DesktopGdi,
    )
}

struct DisplayCalls {
    cursor: unsafe extern "system" fn(*mut POINT) -> i32,
    nearest: unsafe extern "system" fn(POINT, u32) -> HMONITOR,
    info: unsafe extern "system" fn(HMONITOR, *mut MONITORINFO) -> i32,
    last_error: fn() -> std::io::Error,
}

const WINDOWS_DISPLAY: DisplayCalls = DisplayCalls {
    cursor: GetCursorPos,
    nearest: MonitorFromPoint,
    info: GetMonitorInfoW,
    last_error: std::io::Error::last_os_error,
};

fn monitor_info(os: &DisplayCalls) -> Result<MONITORINFO, String> {
    monitor_info_with(
        |cursor| {
            // SAFETY: cursor 指向本次定位过程中独占可写的 POINT。
            let status = unsafe { (os.cursor)(cursor) };
            display_query(status, os.last_error)
        },
        // SAFETY: 只读传入坐标定位显示器；取不到时由空句柄表达。
        |point| unsafe { (os.nearest)(point, MONITOR_DEFAULTTONEAREST) },
        |monitor, info| {
            // SAFETY: monitor 刚成功取得，info 独占可写且 cbSize 已填写。
            let status = unsafe { (os.info)(monitor, info) };
            display_query(status, os.last_error)
        },
    )
}

fn display_query(status: i32, last_error: impl FnOnce() -> std::io::Error) -> std::io::Result<()> {
    if status != 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

fn monitor_info_with(
    cursor_at: impl FnOnce(&mut POINT) -> std::io::Result<()>,
    nearest_monitor: impl FnOnce(POINT) -> HMONITOR,
    read_monitor: impl FnOnce(HMONITOR, &mut MONITORINFO) -> std::io::Result<()>,
) -> Result<MONITORINFO, String> {
    let mut cursor = POINT::default();
    cursor_at(&mut cursor).map_err(|err| os_error("GetCursorPos", "无法定位鼠标", &err))?;
    let monitor = nearest_monitor(cursor);
    if monitor.is_null() {
        return Err(error("无法定位显示器"));
    }
    let mut info = MONITORINFO {
        cbSize: u32::try_from(size_of::<MONITORINFO>())
            .map_err(|_| error("显示器信息结构尺寸无效"))?,
        ..MONITORINFO::default()
    };
    read_monitor(monitor, &mut info)
        .map_err(|err| os_error("GetMonitorInfoW", "无法读取显示器信息", &err))?;
    Ok(info)
}

fn capture_with<H>(
    monitor: impl FnOnce() -> Result<MONITORINFO, String>,
    hide: impl FnOnce() -> Result<H, String>,
    flush: impl FnOnce() -> i32,
    gdi: &impl CaptureGdi,
) -> Result<CaptureFrame, String> {
    let info = monitor()?;
    let area = info.rcMonitor;
    let work = info.rcWork;
    let extent = |start: i32, end: i32, reason| {
        end.checked_sub(start)
            .filter(|&size| size > 0)
            .ok_or_else(|| error(reason))
    };
    let w = extent(area.left, area.right, "显示器尺寸无效")?;
    let h = extent(area.top, area.bottom, "显示器尺寸无效")?;
    // S9-12：工作区非正尺寸（任务栏挤满等异常）在此显式报错，不把非正值
    // 传给结果窗的 scaled_extent（旧实现会钳成 1×1 继续建窗）。
    let work_w = extent(work.left, work.right, "显示器工作区尺寸无效")?;
    let work_h = extent(work.top, work.bottom, "显示器工作区尺寸无效")?;
    let width = w.cast_unsigned() as usize;
    let height = h.cast_unsigned() as usize;
    let len = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| error("显示器尺寸无效"))?;
    let bitmap_info_size =
        u32::try_from(size_of::<BITMAPINFOHEADER>()).map_err(|_| error("位图信息结构尺寸无效"))?;
    let hidden = hide()?;
    {
        // 等待隐藏窗口后的合成帧稳定，不把窗口保持隐藏的总时间混入等待。
        jchtools_foundation::perf::perf_span!("snap_capture_compositor_wait");
        let status = flush();
        if status != 0 {
            tracing::error!(
                event = "ocr_capture_native_failed",
                stage = "DwmFlush",
                error_type = "HRESULT",
                error_code = status,
                "桌面合成刷新失败"
            );
            return Err(error("桌面合成刷新失败"));
        }
    }
    // GDI 区间包含创建、像素读回与资源释放，不包含隐藏及恢复窗口。
    #[cfg(feature = "perf-tracing")]
    let gdi_perf_guard = tracing::info_span!(
        target: "perf",
        "snap_capture_gdi",
        width = w,
        height = h,
        pixel_bytes = len
    )
    .entered();
    let screen = gdi.screen();
    if screen.is_null() {
        return Err(error("无法读取桌面"));
    }
    let mem = gdi.memory(screen);
    let bitmap = if mem.is_null() {
        null_mut()
    } else {
        gdi.bitmap(screen, w, h)
    };
    let old = if bitmap.is_null() {
        null_mut()
    } else {
        gdi.select(mem, bitmap)
    };
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: bitmap_info_size,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..BITMAPINFOHEADER::default()
        },
        ..BITMAPINFO::default()
    };
    let copied = gdi_replaced_ok(old) && gdi.copy(mem, screen, area, (w, h));
    let restored = gdi_replaced_ok(old) && gdi_replaced_ok(gdi.select(mem, old));
    // GetDIBits 要求 bitmap 未选入任何 DC；使用源屏幕 DC 读取已摘下的位图。
    let readback = (copied && restored).then(|| {
        let mut pixels = vec![0; len];
        let complete = gdi.read(screen, bitmap, h, &mut pixels, &mut bmi) == h;
        (complete, pixels)
    });
    // 先销毁内存 DC（即使恢复选中失败也解除位图引用），再销毁位图。
    let dc_released = mem.is_null() || gdi.delete_dc(mem);
    let bitmap_released = bitmap.is_null() || gdi.delete_bitmap(bitmap);
    let screen_released = gdi.release_screen(screen);
    #[cfg(feature = "perf-tracing")]
    drop(gdi_perf_guard);
    drop(hidden);
    if !dc_released || !bitmap_released || !screen_released {
        return Err(error("截图资源清理失败"));
    }
    let Some((true, pixels)) = readback else {
        return Err(error("桌面像素读取失败"));
    };
    if capture_pixels_are_unusable(&pixels) {
        return Err(error("桌面像素缓冲无效"));
    }
    Ok(CaptureFrame {
        width,
        height,
        origin: (area.left, area.top),
        work: (work.left, work.top, work_w, work_h),
        bgra: pixels,
    })
}

/// 原生屏幕对象仅在捕获事务内使用，不跨线程传递或在释放后复用。
trait CaptureGdi {
    fn screen(&self) -> HDC;
    fn memory(&self, screen: HDC) -> HDC;
    fn bitmap(&self, screen: HDC, width: i32, height: i32) -> HBITMAP;
    fn select(&self, dc: HDC, object: HGDIOBJ) -> HGDIOBJ;
    fn copy(
        &self,
        target: HDC,
        source: HDC,
        area: windows_sys::Win32::Foundation::RECT,
        size: (i32, i32),
    ) -> bool;
    fn read(
        &self,
        screen: HDC,
        bitmap: HBITMAP,
        rows: i32,
        pixels: &mut [u8],
        info: &mut BITMAPINFO,
    ) -> i32;
    fn delete_dc(&self, dc: HDC) -> bool;
    fn delete_bitmap(&self, bitmap: HBITMAP) -> bool;
    fn release_screen(&self, screen: HDC) -> bool;
}

/// 单一 Win32 边界：保留原生参数和返回值，由捕获事务解释所有权和错误。
struct GdiCalls {
    get_dc: unsafe extern "system" fn(HWND) -> HDC,
    create_dc: unsafe extern "system" fn(HDC) -> HDC,
    create_bitmap: unsafe extern "system" fn(HDC, i32, i32) -> HBITMAP,
    select_object: unsafe extern "system" fn(HDC, HGDIOBJ) -> HGDIOBJ,
    bit_blt: unsafe extern "system" fn(HDC, i32, i32, i32, i32, HDC, i32, i32, u32) -> i32,
    get_dibits:
        unsafe extern "system" fn(HDC, HBITMAP, u32, u32, *mut c_void, *mut BITMAPINFO, u32) -> i32,
    delete_dc: unsafe extern "system" fn(HDC) -> i32,
    delete_object: unsafe extern "system" fn(HGDIOBJ) -> i32,
    release_dc: unsafe extern "system" fn(HWND, HDC) -> i32,
}

const WINDOWS_GDI: GdiCalls = GdiCalls {
    get_dc: GetDC,
    create_dc: CreateCompatibleDC,
    create_bitmap: CreateCompatibleBitmap,
    select_object: SelectObject,
    bit_blt: BitBlt,
    get_dibits: GetDIBits,
    delete_dc: DeleteDC,
    delete_object: DeleteObject,
    release_dc: ReleaseDC,
};

struct DesktopGdi;

trait GdiSource {
    fn calls(&self) -> &GdiCalls;
}

impl GdiSource for DesktopGdi {
    fn calls(&self) -> &GdiCalls {
        &WINDOWS_GDI
    }
}

impl<T: GdiSource> CaptureGdi for T {
    fn screen(&self) -> HDC {
        // SAFETY: 空窗口获取虚拟桌面 DC；捕获事务负责配对释放。
        unsafe { (self.calls().get_dc)(null_mut()) }
    }

    fn memory(&self, screen: HDC) -> HDC {
        // SAFETY: 捕获事务已获得屏幕 DC，尚未释放。
        unsafe { (self.calls().create_dc)(screen) }
    }

    fn bitmap(&self, screen: HDC, width: i32, height: i32) -> HBITMAP {
        // SAFETY: 屏幕 DC 已取得，尺寸经正值校验。
        unsafe { (self.calls().create_bitmap)(screen, width, height) }
    }

    fn select(&self, dc: HDC, object: HGDIOBJ) -> HGDIOBJ {
        // SAFETY: 事务持有有效的内存 DC；对象是兼容位图或此前替换出的默认位图。
        unsafe { (self.calls().select_object)(dc, object) }
    }

    fn copy(
        &self,
        target: HDC,
        source: HDC,
        area: windows_sys::Win32::Foundation::RECT,
        (width, height): (i32, i32),
    ) -> bool {
        // SAFETY: 两个 DC 有效，源坐标来自显示器矩形。
        unsafe {
            (self.calls().bit_blt)(
                target,
                0,
                0,
                width,
                height,
                source,
                area.left,
                area.top,
                SRCCOPY | CAPTUREBLT,
            ) != 0
        }
    }

    fn read(
        &self,
        screen: HDC,
        bitmap: HBITMAP,
        rows: i32,
        pixels: &mut [u8],
        info: &mut BITMAPINFO,
    ) -> i32 {
        // SAFETY: 位图已从 DC 摘出，缓冲容量与自顶向下的 32 位位图描述完全匹配。
        unsafe {
            (self.calls().get_dibits)(
                screen,
                bitmap,
                0,
                rows.cast_unsigned(),
                pixels.as_mut_ptr().cast(),
                info,
                DIB_RGB_COLORS,
            )
        }
    }

    fn delete_dc(&self, dc: HDC) -> bool {
        // SAFETY: 非空兼容 DC 由捕获事务独占，销毁恰一次。
        unsafe { (self.calls().delete_dc)(dc) != 0 }
    }

    fn delete_bitmap(&self, bitmap: HBITMAP) -> bool {
        // SAFETY: 兼容 DC 已解除位图引用；位图由事务独占。
        unsafe { (self.calls().delete_object)(bitmap) != 0 }
    }

    fn release_screen(&self, screen: HDC) -> bool {
        // SAFETY: 归还 GetDC(null) 获得且尚未释放的屏幕 DC。
        unsafe { (self.calls().release_dc)(null_mut(), screen) != 0 }
    }
}

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests;

#[cfg(test)]
mod native_gdi_tests {
    #![allow(clippy::unwrap_used)]

    use super::{
        c_void, capture_with, monitor_info, DisplayCalls, GdiCalls, GdiSource, BITMAPINFO,
        CAPTUREBLT, DIB_RGB_COLORS, GDI_ERROR, HBITMAP, HDC, HGDIOBJ, HMONITOR, HWND, MONITORINFO,
        MONITOR_DEFAULTTONEAREST, POINT, SRCCOPY,
    };
    use std::{cell::RefCell, mem::size_of, ptr::null_mut, slice};
    use windows_sys::Win32::Foundation::RECT;

    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    enum Failure {
        #[default]
        None,
        Cursor,
        MonitorInfo,
        Restore,
        PartialRead,
        ReleaseScreen,
    }

    #[derive(Default)]
    struct Desktop {
        failure: Failure,
        hidden: bool,
        screen: bool,
        memory: Option<usize>,
        bitmap: Option<[[u8; 4]; 4]>,
        read: bool,
        release_attempted: bool,
        invalid_call: bool,
    }

    const SCREEN: usize = 1;
    const MEMORY: usize = 2;
    const BITMAP: usize = 3;
    const DEFAULT_BITMAP: usize = 4;
    const MONITOR: usize = 5;

    thread_local! {
        static MEMORY_DESKTOP: RefCell<Desktop> = RefCell::new(Desktop::default());
    }

    struct RestoreWindows;
    impl Drop for RestoreWindows {
        fn drop(&mut self) {
            MEMORY_DESKTOP.with_borrow_mut(|state| {
                assert!(state.hidden);
                assert!(
                    state.release_attempted && state.memory.is_none() && state.bitmap.is_none(),
                    "必须先处理截图的全部资源，再恢复窗口"
                );
                state.hidden = false;
            });
        }
    }

    unsafe extern "system" fn cursor(point: *mut POINT) -> i32 {
        if point.is_null() || MEMORY_DESKTOP.with_borrow(|state| state.failure == Failure::Cursor) {
            return 0;
        }
        // SAFETY: 位置输出由调用方提供，指向独占可写的 POINT。
        unsafe { point.write(POINT { x: -6, y: -3 }) };
        1
    }

    unsafe extern "system" fn nearest(point: POINT, fallback: u32) -> HMONITOR {
        if (point.x, point.y) == (-6, -3) && fallback == MONITOR_DEFAULTTONEAREST {
            MONITOR as HMONITOR
        } else {
            null_mut()
        }
    }

    unsafe extern "system" fn info(monitor: HMONITOR, buffer: *mut MONITORINFO) -> i32 {
        if monitor as usize != MONITOR
            || buffer.is_null()
            || MEMORY_DESKTOP.with_borrow(|state| state.failure == Failure::MonitorInfo)
        {
            return 0;
        }
        // SAFETY: buffer 指向调用方传入且已初始化的 MONITORINFO。
        let size = unsafe { (*buffer).cbSize };
        if size as usize != size_of::<MONITORINFO>() {
            return 0;
        }
        // SAFETY: buffer 本次调用期间独占，且其 cbSize 已验证。
        unsafe {
            buffer.write(MONITORINFO {
                cbSize: size,
                rcMonitor: RECT {
                    left: -7,
                    top: -3,
                    right: -5,
                    bottom: -1,
                },
                rcWork: RECT {
                    left: -7,
                    top: -3,
                    right: -5,
                    bottom: -2,
                },
                ..MONITORINFO::default()
            })
        };
        1
    }

    const MEMORY_DISPLAY: DisplayCalls = DisplayCalls {
        cursor,
        nearest,
        info,
        last_error: || std::io::Error::from_raw_os_error(5),
    };

    unsafe extern "system" fn get_dc(owner: HWND) -> HDC {
        MEMORY_DESKTOP.with_borrow_mut(|state| {
            if !owner.is_null() || !state.hidden || state.screen {
                state.invalid_call = true;
                return null_mut();
            }
            state.screen = true;
            SCREEN as HDC
        })
    }

    unsafe extern "system" fn create_dc(screen: HDC) -> HDC {
        MEMORY_DESKTOP.with_borrow_mut(|state| {
            if !state.screen || screen as usize != SCREEN || state.memory.is_some() {
                state.invalid_call = true;
                return null_mut();
            }
            state.memory = Some(DEFAULT_BITMAP);
            MEMORY as HDC
        })
    }

    unsafe extern "system" fn create_bitmap(screen: HDC, w: i32, h: i32) -> HBITMAP {
        MEMORY_DESKTOP.with_borrow_mut(|state| {
            if !state.screen
                || screen as usize != SCREEN
                || state.bitmap.is_some()
                || (w, h) != (2, 2)
            {
                state.invalid_call = true;
                return null_mut();
            }
            state.bitmap = Some([[0; 4]; 4]);
            BITMAP as HBITMAP
        })
    }

    unsafe extern "system" fn select_object(dc: HDC, object: HGDIOBJ) -> HGDIOBJ {
        MEMORY_DESKTOP.with_borrow_mut(|state| {
            let token = object as usize;
            if dc as usize != MEMORY
                || state.memory.is_none()
                || !(token == DEFAULT_BITMAP || (token == BITMAP && state.bitmap.is_some()))
            {
                state.invalid_call = true;
                return null_mut();
            }
            if token == DEFAULT_BITMAP && state.failure == Failure::Restore {
                return GDI_ERROR as isize as HGDIOBJ;
            }
            state.memory.replace(token).unwrap_or_default() as HGDIOBJ
        })
    }

    unsafe extern "system" fn bit_blt(
        target: HDC,
        dx: i32,
        dy: i32,
        w: i32,
        h: i32,
        screen: HDC,
        sx: i32,
        sy: i32,
        op: u32,
    ) -> i32 {
        MEMORY_DESKTOP.with_borrow_mut(|state| {
            if !state.screen
                || (target as usize, screen as usize, state.memory)
                    != (MEMORY, SCREEN, Some(BITMAP))
                || (dx, dy, w, h) != (0, 0, 2, 2)
                || op & SRCCOPY != SRCCOPY
            {
                state.invalid_call = true;
                return 0;
            }
            let mut pixels = [[0; 4]; 4];
            // 虚拟桌面由不同的坐标着色；错误显示器或左右/上下偏移会改变输出。
            for (index, pixel) in pixels.iter_mut().enumerate() {
                let x = sx.wrapping_add(i32::from(index % 2 != 0));
                let y = sy.wrapping_add(i32::from(index >= 2));
                let overlay_color = if (x, y) == (-6, -2) && op & CAPTUREBLT != 0 {
                    125
                } else {
                    0
                };
                *pixel = [x.to_le_bytes()[0], y.to_le_bytes()[0], overlay_color, 0];
            }
            state.bitmap = Some(pixels);
            1
        })
    }

    unsafe extern "system" fn get_dibits(
        screen: HDC,
        bitmap: HBITMAP,
        first: u32,
        rows: u32,
        data: *mut c_void,
        info: *mut BITMAPINFO,
        usage: u32,
    ) -> i32 {
        MEMORY_DESKTOP.with_borrow_mut(|state| {
            if !state.screen
                || state.memory == Some(BITMAP)
                || (screen as usize, bitmap as usize) != (SCREEN, BITMAP)
                || info.is_null()
                || data.is_null()
            {
                state.invalid_call = true;
                return 0;
            }
            // SAFETY: 本次读回提供存活的 BITMAPINFO 与 2×2 BGRA 缓冲区。
            let header = unsafe { (*info).bmiHeader };
            if (first, rows, usage, header.biWidth, header.biBitCount)
                != (0, 2, DIB_RGB_COLORS, 2, 32)
            {
                return 0;
            }
            let Some(source) = state.bitmap else {
                state.invalid_call = true;
                return 0;
            };
            let read_rows = if state.failure == Failure::PartialRead {
                1
            } else {
                2
            };
            // SAFETY: 上方只接受两行、每行两个 32 位像素；只写模拟 API 实际返回的行。
            let target =
                unsafe { slice::from_raw_parts_mut(data.cast::<[u8; 4]>(), 2 * read_rows) };
            if header.biHeight < 0 {
                target.copy_from_slice(&source[..target.len()]);
            } else {
                let bottom_up = [source[2], source[3], source[0], source[1]];
                target.copy_from_slice(&bottom_up[..target.len()]);
            }
            state.read = true;
            i32::try_from(read_rows).unwrap_or_default()
        })
    }

    unsafe extern "system" fn delete_dc(dc: HDC) -> i32 {
        MEMORY_DESKTOP.with_borrow_mut(|state| {
            if dc as usize != MEMORY || state.memory.take().is_none() {
                state.invalid_call = true;
                return 0;
            }
            1
        })
    }

    unsafe extern "system" fn delete_object(bitmap: HGDIOBJ) -> i32 {
        MEMORY_DESKTOP.with_borrow_mut(|state| {
            if state.memory == Some(BITMAP)
                || bitmap as usize != BITMAP
                || state.bitmap.take().is_none()
            {
                state.invalid_call = true;
                return 0;
            }
            1
        })
    }

    unsafe extern "system" fn release_dc(owner: HWND, dc: HDC) -> i32 {
        MEMORY_DESKTOP.with_borrow_mut(|state| {
            if !owner.is_null()
                || dc as usize != SCREEN
                || !state.screen
                || state.release_attempted
                || state.memory.is_some()
                || state.bitmap.is_some()
            {
                state.invalid_call = true;
                return 0;
            }
            state.release_attempted = true;
            if state.failure == Failure::ReleaseScreen {
                return 0;
            }
            state.screen = false;
            1
        })
    }

    const MEMORY_GDI: GdiCalls = GdiCalls {
        get_dc,
        create_dc,
        create_bitmap,
        select_object,
        bit_blt,
        get_dibits,
        delete_dc,
        delete_object,
        release_dc,
    };

    struct MemoryGdi;
    impl GdiSource for MemoryGdi {
        fn calls(&self) -> &GdiCalls {
            &MEMORY_GDI
        }
    }

    #[test]
    fn capture_native_scanlines_and_cleanup_keep_precise_failure_boundaries() {
        for (failure, reason) in [
            (Failure::None, None),
            (Failure::Cursor, Some("截图失败：无法定位鼠标")),
            (Failure::MonitorInfo, Some("截图失败：无法读取显示器信息")),
            (Failure::Restore, Some("截图失败：桌面像素读取失败")),
            (Failure::PartialRead, Some("截图失败：桌面像素读取失败")),
            (Failure::ReleaseScreen, Some("截图失败：截图资源清理失败")),
        ] {
            MEMORY_DESKTOP.set(Desktop {
                failure,
                ..Desktop::default()
            });
            let captured = capture_with(
                || monitor_info(&MEMORY_DISPLAY),
                || {
                    MEMORY_DESKTOP.with_borrow_mut(|state| state.hidden = true);
                    Ok(RestoreWindows)
                },
                || 0,
                &MemoryGdi,
            );
            if let Some(reason) = reason {
                assert_eq!(captured.err().as_deref(), Some(reason));
            } else {
                let frame = captured.unwrap();
                assert_eq!(
                    (frame.width, frame.height, frame.work),
                    (2, 2, (-7, -3, 2, 1))
                );
                assert_eq!(
                    frame.bgra,
                    [249, 253, 0, 0, 250, 253, 0, 0, 249, 254, 0, 0, 250, 254, 125, 0,]
                );
            }
            MEMORY_DESKTOP.with_borrow(|state| {
                assert!(!state.invalid_call && !state.hidden);
                assert_eq!(state.screen, failure == Failure::ReleaseScreen);
                let acquired = !matches!(failure, Failure::Cursor | Failure::MonitorInfo);
                assert_eq!(state.release_attempted, acquired);
                assert_eq!(state.read, acquired && failure != Failure::Restore);
            });
        }
    }
}
