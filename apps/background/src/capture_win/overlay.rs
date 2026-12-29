//! 冻结帧全屏框选遮罩：暗色蒙层、选区预览、鼠标/键盘交互与裁剪提交（O-18）。

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{
    error, gdi_replaced_ok, interpret_message_result, wide, BgrImage, CaptureFrame, CaptureGdi,
    DesktopGdi,
};
use windows_sys::Win32::Foundation::{HINSTANCE, HMODULE, HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    AlphaBlend, BitBlt, CreateSolidBrush, DeleteObject, FrameRect, GetDC, IntersectClipRect,
    InvalidateRect, PatBlt, ReleaseDC, RestoreDC, SaveDC, StretchDIBits, UpdateWindow,
    ValidateRect, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLACKNESS, BLENDFUNCTION,
    DIB_RGB_COLORS, HBITMAP, HBRUSH, HDC, HGDIOBJ, SRCCOPY,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, LoadCursorW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetCursor, SetForegroundWindow, ShowWindow,
    TranslateMessage, HCURSOR, HMENU, IDC_CROSS, MSG, SW_SHOW, WM_APP, WM_CLOSE, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR,
    WNDCLASSW, WS_EX_TOPMOST, WS_POPUP,
};

const WM_DONE: u32 = WM_APP + 18;

pub(super) struct BackBuffer<'a, G: CaptureGdi> {
    gdi: &'a G,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
}
impl<'a, G: CaptureGdi> BackBuffer<'a, G> {
    pub(super) fn new(gdi: &'a G, screen: HDC, width: i32, height: i32) -> Option<Self> {
        let dc = gdi.memory(screen);
        if dc.is_null() {
            return None;
        }
        let bitmap = gdi.bitmap(screen, width, height);
        if bitmap.is_null() {
            gdi.delete_dc(dc);
            return None;
        }
        let old = gdi.select(dc, bitmap);
        if !gdi_replaced_ok(old) {
            gdi.delete_dc(dc);
            gdi.delete_bitmap(bitmap);
            return None;
        }
        Some(Self {
            gdi,
            dc,
            bitmap,
            old,
        })
    }
}
impl<G: CaptureGdi> Drop for BackBuffer<'_, G> {
    fn drop(&mut self) {
        self.gdi.select(self.dc, self.old);
        // 即使选回旧位图失败，也须先销毁 DC 解除对离屏位图的引用。
        self.gdi.delete_dc(self.dc);
        self.gdi.delete_bitmap(self.bitmap);
    }
}

enum Completion {
    Posted,
    Local(bool),
}

struct Overlay<'a, G: CaptureGdi> {
    frame: CaptureFrame,
    drag: Drag,
    painted: Result<(), &'static str>,
    completion: Option<Completion>,
    buffer_size: (i32, i32),
    shade: BackBuffer<'a, G>,
    buffer: BackBuffer<'a, G>,
}
thread_local! { static OVERLAY: RefCell<Option<Overlay<'static, DesktopGdi>>> = const { RefCell::new(None) }; }
static ACTIVE_OVERLAY: AtomicUsize = AtomicUsize::new(0);

/// 请求当前框选窗口结束并按取消处理；可从服务或托盘控制线程安全调用。
///
/// # Returns
/// 当前存在框选窗口且消息已投递时返回 `true`。
pub fn cancel_selection() -> bool {
    cancel_with(&ACTIVE_OVERLAY, &WINDOWS_OVERLAY)
}

fn cancel_with(active: &AtomicUsize, calls: &OverlayCalls) -> bool {
    let hwnd = active.load(Ordering::Acquire) as HWND;
    !hwnd.is_null() && calls.post_end(hwnd, false)
}
fn point_from_lparam(l: isize) -> POINT {
    // Win32 mouse lParam stores signed 16-bit x/y coordinates in its low two words.
    let bytes = l.to_le_bytes();
    POINT {
        x: i32::from(i16::from_le_bytes([bytes[0], bytes[1]])),
        y: i32::from(i16::from_le_bytes([bytes[2], bytes[3]])),
    }
}
pub(super) fn selection(a: POINT, b: POINT) -> RECT {
    RECT {
        left: a.x.min(b.x),
        top: a.y.min(b.y),
        right: a.x.max(b.x),
        bottom: a.y.max(b.y),
    }
}

/// 完成消息明确区分提交与取消，不能把取消前已写入的选区当成提交。
pub(super) fn completed_selection(selected: Option<RECT>, submitted: bool) -> Option<RECT> {
    if submitted {
        selected
    } else {
        None
    }
}

#[derive(Default)]
struct Drag {
    start: Option<POINT>,
    end: POINT,
    selected: Option<RECT>,
}

impl Drag {
    fn start(&mut self, point: POINT) {
        self.start = Some(point);
        self.end = point;
    }

    fn move_to(&mut self, point: POINT) -> bool {
        if self.start.is_some() {
            self.end = point;
            true
        } else {
            false
        }
    }

    fn release(&mut self, point: POINT) {
        if let Some(start) = self.start {
            self.selected = Some(selection(start, point));
        }
    }

    fn outline(&self) -> Option<RECT> {
        self.start.map(|start| selection(start, self.end))
    }
}

// O-18：在离屏合成整帧；选区只改变目标剪裁，不能改变冻结帧的源坐标。
fn paint_overlay(
    canvas: &DesktopCanvas<'_>,
    frame: &CaptureFrame,
    outline: Option<RECT>,
    width: i32,
    height: i32,
) -> Result<(), &'static str> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(u32::MAX),
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..BITMAPINFOHEADER::default()
        },
        ..BITMAPINFO::default()
    };
    canvas.draw_frozen(&frame.bgra, &info)?;
    canvas.shade(BLENDFUNCTION {
        BlendOp: AC_SRC_OVER.to_le_bytes()[0],
        BlendFlags: 0,
        SourceConstantAlpha: 0x50,
        AlphaFormat: 0,
    })?;
    if let Some(outline) = outline {
        if outline.right > outline.left && outline.bottom > outline.top {
            let saved = canvas.save_clip();
            if saved != 0 {
                canvas.clip(outline);
                let result = canvas.draw_frozen(&frame.bgra, &info);
                canvas.restore_clip(saved);
                result?;
            }
        }
        let brush = canvas.brush(0x0000_ffff);
        if !brush.is_null() {
            canvas.outline(outline, brush);
            canvas.delete_brush(brush);
        }
    }
    canvas.present()
}

struct DesktopCanvas<'a> {
    calls: &'a OverlayCalls,
    dc: HDC,
    target: HDC,
    shade: HDC,
    width: i32,
    height: i32,
}

impl DesktopCanvas<'_> {
    fn draw_frozen(&self, pixels: &[u8], info: &BITMAPINFO) -> Result<(), &'static str> {
        // SAFETY: 离屏 DC 属于当前遮罩；存活的 BGRA 缓冲由 info 完整描述。
        let lines = unsafe {
            (self.calls.stretch)(
                self.dc,
                0,
                0,
                self.width,
                self.height,
                0,
                0,
                self.width,
                self.height,
                pixels.as_ptr().cast(),
                info,
                DIB_RGB_COLORS,
                SRCCOPY,
            )
        };
        (lines > 0).then_some(()).ok_or("StretchDIBits")
    }

    fn shade(&self, blend: BLENDFUNCTION) -> Result<(), &'static str> {
        // SAFETY: shade 是已涂黑的 1×1 兼容位图 DC。
        let blended = unsafe {
            (self.calls.alpha_blend)(
                self.dc,
                0,
                0,
                self.width,
                self.height,
                self.shade,
                0,
                0,
                1,
                1,
                blend,
            )
        };
        (blended != 0).then_some(()).ok_or("AlphaBlend")
    }

    fn save_clip(&self) -> i32 {
        // SAFETY: 离屏 DC 在整帧合成期间保持有效。
        unsafe { (self.calls.save_dc)(self.dc) }
    }

    fn clip(&self, rect: RECT) {
        // SAFETY: GDI 与窗口裁剪区取交集，不会读取显示器外像素。
        unsafe { (self.calls.intersect_clip)(self.dc, rect.left, rect.top, rect.right, rect.bottom) };
    }

    fn restore_clip(&self, saved: i32) {
        // SAFETY: saved 是同一 DC 刚成功保存的状态。
        unsafe { (self.calls.restore_dc)(self.dc, saved) };
    }

    fn brush(&self, color: u32) -> HBRUSH {
        // SAFETY: 仅按颜色创建临时画刷。
        unsafe { (self.calls.create_brush)(color) }
    }

    fn outline(&self, rect: RECT, brush: HBRUSH) {
        // SAFETY: DC、栈上矩形和本帧刚创建的非空画刷均存活。
        unsafe { (self.calls.frame_rect)(self.dc, &raw const rect, brush) };
    }

    fn delete_brush(&self, brush: HBRUSH) {
        // SAFETY: 画刷未选入 DC，按创建操作配对释放。
        unsafe { (self.calls.delete_object)(brush) };
    }

    fn present(&self) -> Result<(), &'static str> {
        // SAFETY: 两个 DC 均在本帧期间有效；一次性提交完整离屏帧。
        let presented = unsafe {
            (self.calls.bit_blt)(
                self.target,
                0,
                0,
                self.width,
                self.height,
                self.dc,
                0,
                0,
                SRCCOPY,
            )
        };
        (presented != 0).then_some(()).ok_or("BitBlt")
    }
}

enum InputEffect {
    Capture,
    Redraw,
    Done(bool),
    Consumed,
}

fn handle_input(msg: u32, w: usize, l: isize, mut drag: Option<&mut Drag>) -> Option<InputEffect> {
    match msg {
        WM_LBUTTONDOWN => {
            if let Some(drag) = drag {
                drag.start(point_from_lparam(l));
            }
            Some(InputEffect::Capture)
        }
        WM_MOUSEMOVE => {
            if drag
                .as_mut()
                .is_some_and(|drag| drag.move_to(point_from_lparam(l)))
            {
                Some(InputEffect::Redraw)
            } else {
                Some(InputEffect::Consumed)
            }
        }
        WM_LBUTTONUP => {
            if let Some(drag) = drag {
                drag.release(point_from_lparam(l));
            }
            Some(InputEffect::Done(true))
        }
        WM_KEYDOWN if w == usize::from(VK_ESCAPE) => Some(InputEffect::Done(false)),
        WM_RBUTTONDOWN | WM_CLOSE => Some(InputEffect::Done(false)),
        _ => None,
    }
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    OVERLAY.with(|slot| process_message(slot, &WINDOWS_OVERLAY, hwnd, msg, w, l))
}

fn process_message<G: CaptureGdi>(
    slot: &RefCell<Option<Overlay<'_, G>>>,
    output: &OverlayCalls,
    hwnd: HWND,
    msg: u32,
    w: usize,
    l: isize,
) -> isize {
    match msg {
        WM_ERASEBKGND => return 1,
        WM_SETCURSOR => {
            output.crosshair();
            return 1;
        }
        WM_PAINT => {
            if let Some(state) = slot.borrow_mut().as_mut() {
                let (width, height) = state.buffer_size;
                state.painted = if let Some(canvas) =
                    output.begin_paint(hwnd, state.buffer.dc, state.shade.dc, width, height)
                {
                    let result = paint_overlay(&canvas, &state.frame, state.drag.outline(), width, height);
                    output.end_paint(hwnd, &canvas);
                    result
                } else {
                    Err("GetDC")
                };
            }
            output.validate(hwnd);
            return 0;
        }
        _ => {}
    }
    if msg == WM_LBUTTONUP {
        output.release_capture();
    }
    let effect = if matches!(msg, WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP) {
        handle_input(
            msg,
            w,
            l,
            slot.borrow_mut().as_mut().map(|state| &mut state.drag),
        )
    } else {
        handle_input(msg, w, l, None)
    };
    match effect {
        Some(InputEffect::Capture) => output.capture(hwnd),
        Some(InputEffect::Redraw) => output.redraw(hwnd),
        Some(InputEffect::Done(submit)) => {
            let completion = if output.post_end(hwnd, submit) {
                Completion::Posted
            } else {
                Completion::Local(submit)
            };
            // 仅首个决定投递失败时才在分发后直接结束，不能越过先入队的取消。
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.completion.get_or_insert(completion);
            }
        }
        Some(InputEffect::Consumed) => {}
        None => return output.default_message(hwnd, msg, w, l),
    }
    0
}

/// 展示冻结全屏框选；用户取消或任一边小于八像素返回 None。
/// 返回裁剪后的 BGR 与选区所属显示器工作区。
pub type SelectedImage = Option<(BgrImage, (i32, i32, i32, i32))>;
pub fn select(
    frame: CaptureFrame,
    perf_parent: &tracing::Span,
    cancelled: &AtomicBool,
) -> Result<SelectedImage, String> {
    OVERLAY.with(|slot| {
        select_with(
            frame,
            perf_parent,
            slot,
            &ACTIVE_OVERLAY,
            &DesktopGdi,
            &WINDOWS_OVERLAY,
            cancelled,
        )
    })
}

fn select_with<'a, G: CaptureGdi>(
    frame: CaptureFrame,
    perf_parent: &tracing::Span,
    slot: &RefCell<Option<Overlay<'a, G>>>,
    active: &AtomicUsize,
    gdi: &'a G,
    window: &OverlayCalls,
    cancelled: &AtomicBool,
) -> Result<SelectedImage, String> {
    // 显式父关联使等待期间无需 enter 任务根；关闭性能特性时不产生额外工作。
    #[cfg(not(feature = "perf-tracing"))]
    let _ = perf_parent;
    // 创建区间包含遮罩位图、窗口显示及首次绘制，不含用户框选等待。
    #[cfg(feature = "perf-tracing")]
    let show_perf_guard = tracing::info_span!(
        target: "perf",
        parent: perf_parent,
        "snap_selection_overlay_show",
        width = frame.width,
        height = frame.height
    )
    .entered();
    let frame_width = i32::try_from(frame.width).map_err(|_| error("框选宽度无效"))?;
    let frame_height = i32::try_from(frame.height).map_err(|_| error("框选高度无效"))?;
    let origin = frame.origin;
    let screen = gdi.screen();
    if screen.is_null() {
        return Err(error("无法创建框选遮罩"));
    }
    let shade = BackBuffer::new(gdi, screen, 1, 1);
    let buffer = shade
        .as_ref()
        .filter(|shade| window.paint_black(shade.dc))
        .and_then(|_| BackBuffer::new(gdi, screen, frame_width, frame_height));
    gdi.release_screen(screen);
    let (Some(shade), Some(buffer)) = (shade, buffer) else {
        return Err(error("无法创建框选遮罩"));
    };
    if cancelled.load(Ordering::Acquire) {
        return Ok(None);
    }
    *slot.borrow_mut() = Some(Overlay {
        frame,
        drag: Drag::default(),
        painted: Err("WM_PAINT"),
        completion: None,
        buffer_size: (frame_width, frame_height),
        shade,
        buffer,
    });
    let hwnd = window.create(origin, (frame_width, frame_height));
    if hwnd.is_null() {
        slot.borrow_mut().take();
        return Err(error("无法创建冻结框选窗口"));
    }
    active.store(hwnd as usize, Ordering::Release);
    let first_paint = if cancelled.load(Ordering::Acquire) {
        Ok(())
    } else {
        window.show(hwnd);
        // 系统可能拒绝激活；即使如此，也不能推迟冻结帧的首次绘制。
        window.try_foreground(hwnd);
        if window.paint_now(hwnd) {
            let status = || {
                slot.borrow()
                    .as_ref()
                    .map_or(Err("WM_PAINT"), |state| state.painted)
            };
            if let Err(api) = status() {
                tracing::warn!(
                    event = "ocr_overlay_paint_retry",
                    stage = api,
                    "冻结框选首次绘制未完成，立即重绘"
                );
                process_message(slot, window, hwnd, WM_PAINT, 0, 0);
            }
            status()
        } else {
            Err("UpdateWindow")
        }
    };
    #[cfg(feature = "perf-tracing")]
    drop(show_perf_guard);
    // 不 enter：消息循环墙钟是用户停留，不计入计算耗时。
    #[cfg(feature = "perf-tracing")]
    let wait_perf_span = tracing::info_span!(
        target: "perf", parent: perf_parent, "snap_selection_wait",
        submitted = tracing::field::Empty, message_failed = tracing::field::Empty
    );
    let submitted = match first_paint {
        Ok(()) => selection_loop(hwnd, window, slot, cancelled),
        Err(api) => {
            tracing::error!(
                event = "ocr_overlay_paint_failed",
                stage = api,
                "冻结框选绘制失败，关闭遮罩"
            );
            Err(error("无法绘制冻结框选窗口"))
        }
    };
    #[cfg(feature = "perf-tracing")]
    {
        wait_perf_span.record("submitted", matches!(submitted, Ok(true)));
        wait_perf_span.record("message_failed", submitted.is_err());
        drop(wait_perf_span);
    }
    #[cfg(feature = "perf-tracing")]
    let teardown_perf_guard = tracing::info_span!(
        target: "perf", parent: perf_parent, "snap_selection_overlay_destroy"
    )
    .entered();
    // 先注销活动句柄，再销毁窗口，最后释放窗口过程使用的帧缓冲。
    active.store(0, Ordering::Release);
    window.destroy(hwnd);
    let Some(state) = slot.borrow_mut().take() else {
        return Err(error("框选状态丢失"));
    };
    #[cfg(feature = "perf-tracing")]
    drop(teardown_perf_guard);
    finish_selection(&state.frame, state.drag.selected, submitted, perf_parent)
}

struct OverlayCalls {
    stretch: unsafe extern "system" fn(
        HDC,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        *const c_void,
        *const BITMAPINFO,
        u32,
        u32,
    ) -> i32,
    alpha_blend: unsafe extern "system" fn(
        HDC,
        i32,
        i32,
        i32,
        i32,
        HDC,
        i32,
        i32,
        i32,
        i32,
        BLENDFUNCTION,
    ) -> i32,
    save_dc: unsafe extern "system" fn(HDC) -> i32,
    intersect_clip: unsafe extern "system" fn(HDC, i32, i32, i32, i32) -> i32,
    restore_dc: unsafe extern "system" fn(HDC, i32) -> i32,
    create_brush: unsafe extern "system" fn(u32) -> HBRUSH,
    frame_rect: unsafe extern "system" fn(HDC, *const RECT, HBRUSH) -> i32,
    delete_object: unsafe extern "system" fn(HGDIOBJ) -> i32,
    bit_blt: unsafe extern "system" fn(HDC, i32, i32, i32, i32, HDC, i32, i32, u32) -> i32,
    load_cursor: unsafe extern "system" fn(HINSTANCE, *const u16) -> HCURSOR,
    set_cursor: unsafe extern "system" fn(HCURSOR) -> HCURSOR,
    get_dc: unsafe extern "system" fn(HWND) -> HDC,
    release_dc: unsafe extern "system" fn(HWND, HDC) -> i32,
    validate_rect: unsafe extern "system" fn(HWND, *const RECT) -> i32,
    set_capture: unsafe extern "system" fn(HWND) -> HWND,
    release_mouse: unsafe extern "system" fn() -> i32,
    invalidate_rect: unsafe extern "system" fn(HWND, *const RECT, i32) -> i32,
    post_message: unsafe extern "system" fn(HWND, u32, usize, isize) -> i32,
    def_window_proc: unsafe extern "system" fn(HWND, u32, usize, isize) -> isize,
    pat_blt: unsafe extern "system" fn(HDC, i32, i32, i32, i32, u32) -> i32,
    get_module: unsafe extern "system" fn(*const u16) -> HMODULE,
    register_class: unsafe extern "system" fn(*const WNDCLASSW) -> u16,
    create_window: unsafe extern "system" fn(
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
        *const c_void,
    ) -> HWND,
    show_window: unsafe extern "system" fn(HWND, i32) -> i32,
    foreground: unsafe extern "system" fn(HWND) -> i32,
    update_window: unsafe extern "system" fn(HWND) -> i32,
    get_message: unsafe extern "system" fn(*mut MSG, HWND, u32, u32) -> i32,
    post_quit: unsafe extern "system" fn(i32),
    translate_message: unsafe extern "system" fn(*const MSG) -> i32,
    dispatch_message: unsafe extern "system" fn(*const MSG) -> isize,
    destroy_window: unsafe extern "system" fn(HWND) -> i32,
}

const WINDOWS_OVERLAY: OverlayCalls = OverlayCalls {
    stretch: StretchDIBits,
    alpha_blend: AlphaBlend,
    save_dc: SaveDC,
    intersect_clip: IntersectClipRect,
    restore_dc: RestoreDC,
    create_brush: CreateSolidBrush,
    frame_rect: FrameRect,
    delete_object: DeleteObject,
    bit_blt: BitBlt,
    load_cursor: LoadCursorW,
    set_cursor: SetCursor,
    get_dc: GetDC,
    release_dc: ReleaseDC,
    validate_rect: ValidateRect,
    set_capture: SetCapture,
    release_mouse: ReleaseCapture,
    invalidate_rect: InvalidateRect,
    post_message: PostMessageW,
    def_window_proc: DefWindowProcW,
    pat_blt: PatBlt,
    get_module: GetModuleHandleW,
    register_class: RegisterClassW,
    create_window: CreateWindowExW,
    show_window: ShowWindow,
    foreground: SetForegroundWindow,
    update_window: UpdateWindow,
    get_message: GetMessageW,
    post_quit: PostQuitMessage,
    translate_message: TranslateMessage,
    dispatch_message: DispatchMessageW,
    destroy_window: DestroyWindow,
};

impl OverlayCalls {
    fn crosshair(&self) {
        // SAFETY: 从系统取得共享的十字光标，仅用于当前线程。
        let cursor = unsafe { (self.load_cursor)(null_mut(), IDC_CROSS) };
        // SAFETY: 句柄来自系统共享资源，无需自行销毁。
        unsafe { (self.set_cursor)(cursor) };
    }

    fn begin_paint(
        &self,
        hwnd: HWND,
        dc: HDC,
        shade: HDC,
        width: i32,
        height: i32,
    ) -> Option<DesktopCanvas<'_>> {
        // SAFETY: HWND 属于当前窗口过程；DC 在本帧结束时由 end_paint 归还。
        let target = unsafe { (self.get_dc)(hwnd) };
        (!target.is_null()).then_some(DesktopCanvas {
            calls: self,
            dc,
            shade,
            target,
            width,
            height,
        })
    }

    fn end_paint(&self, hwnd: HWND, canvas: &DesktopCanvas<'_>) {
        // SAFETY: target 对应 begin_paint 中成功获取的 DC。
        unsafe { (self.release_dc)(hwnd, canvas.target) };
    }

    fn validate(&self, hwnd: HWND) {
        // SAFETY: HWND 有效，空矩形表示验证整个客户区。
        unsafe { (self.validate_rect)(hwnd, null()) };
    }

    fn capture(&self, hwnd: HWND) {
        // SAFETY: HWND 正在处理鼠标消息；窗口销毁即解除捕获。
        unsafe { (self.set_capture)(hwnd) };
    }

    fn release_capture(&self) {
        // SAFETY: 释放当前线程的捕获；未持有捕获时也可调用。
        unsafe { (self.release_mouse)() };
    }

    fn redraw(&self, hwnd: HWND) {
        // SAFETY: HWND 仍有效；整窗重绘且不擦背景。
        unsafe { (self.invalidate_rect)(hwnd, null(), 0) };
    }

    fn post_end(&self, hwnd: HWND, submit: bool) -> bool {
        // SAFETY: HWND 来自当前过程或活动遮罩槽；只投递值类型的完成标志。
        let sent = unsafe { (self.post_message)(hwnd, WM_DONE, usize::from(submit), 0) != 0 };
        if !sent {
            let reason = std::io::Error::last_os_error();
            tracing::warn!(
                event = "ocr_overlay_post_failed",
                stage = "PostMessageW",
                submit,
                error_code = reason.raw_os_error(),
                "框选结束消息投递失败"
            );
        }
        sent
    }

    fn default_message(&self, hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
        // SAFETY: 将未消费的消息原样交还给默认窗口过程。
        unsafe { (self.def_window_proc)(hwnd, msg, w, l) }
    }

    fn paint_black(&self, dc: HDC) -> bool {
        // SAFETY: DC 持有已选中的 1×1 兼容位图。
        unsafe { (self.pat_blt)(dc, 0, 0, 1, 1, BLACKNESS) != 0 }
    }

    fn create(&self, (x, y): (i32, i32), (w, h): (i32, i32)) -> HWND {
        let class = wide("JchSnapOcrFrozenSelection");
        let caption = wide("截图 OCR 框选");
        // SAFETY: 模块名传 null 取当前进程 EXE 的模块句柄，进程存活期间保持有效。
        let instance = unsafe { (self.get_module)(null()) };
        let wnd = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(overlay_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
        };
        // 窗口过程与线程局部 Overlay 同线程；窗口销毁后才释放图像。
        // SAFETY: wnd 指向本栈上已完整填写的 WNDCLASSW，其 lpszClassName 指向的宽字符串
        // 以 NUL 结尾且在注册期间存活；同名类已注册时仍可继续创建窗口。
        unsafe { (self.register_class)(&raw const wnd) };
        // SAFETY: class/caption 均为 NUL 结尾的宽字符串且调用期间存活；instance 来自
        // GetModuleHandleW；创建参数指针为 null 表示无附加数据。
        unsafe {
            (self.create_window)(
                WS_EX_TOPMOST,
                class.as_ptr(),
                caption.as_ptr(),
                WS_POPUP,
                x,
                y,
                w,
                h,
                null_mut(),
                null_mut(),
                instance,
                null_mut(),
            )
        }
    }

    fn show(&self, hwnd: HWND) {
        // SAFETY: hwnd 是刚创建的有效窗口；SW_SHOW 只负责显示，不改变放置状态。
        unsafe { (self.show_window)(hwnd, SW_SHOW) };
    }

    fn try_foreground(&self, hwnd: HWND) {
        // SAFETY: 同一有效窗口；置前失败只影响激活顺序。
        unsafe { (self.foreground)(hwnd) };
    }

    fn paint_now(&self, hwnd: HWND) -> bool {
        // SAFETY: 同一有效窗口；请求一次立即重绘。
        unsafe { (self.update_window)(hwnd) != 0 }
    }

    fn next(&self, msg: &mut MSG) -> i32 {
        // SAFETY: msg 独占可写；接收本线程全部窗口的消息。
        unsafe { (self.get_message)(msg, null_mut(), 0, 0) }
    }

    fn dispatch(&self, msg: &MSG) {
        // SAFETY: GetMessageW 成功返回后，msg 已填充且在分发期间存活。
        unsafe { (self.translate_message)(msg) };
        // SAFETY: 同一条已成功读取的合法 Win32 消息。
        unsafe { (self.dispatch_message)(msg) };
    }

    fn destroy(&self, hwnd: HWND) {
        // SAFETY: hwnd 属于已退出消息循环的框选窗口。
        unsafe { (self.destroy_window)(hwnd) };
    }
}

fn selection_loop<G: CaptureGdi>(
    hwnd: HWND,
    window: &OverlayCalls,
    slot: &RefCell<Option<Overlay<'_, G>>>,
    cancelled: &AtomicBool,
) -> Result<bool, String> {
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Ok(false);
        }
        if let Some(Completion::Local(submit)) = slot
            .borrow()
            .as_ref()
            .and_then(|state| state.completion.as_ref())
        {
            tracing::info!(
                event = "ocr_overlay_completed_locally",
                submit,
                "框选按本地决定结束"
            );
            return Ok(*submit);
        }
        let mut msg = MSG::default();
        if !interpret_message_result(window.next(&mut msg))? {
            // WM_QUIT 属于外层托盘循环，保留原退出码的低 32 位。
            let [a, b, c, d, ..] = msg.wParam.to_le_bytes();
            let code = i32::from_le_bytes([a, b, c, d]);
            // SAFETY: 向本线程的外层消息循环交还退出请求，无借用参数。
            unsafe { (window.post_quit)(code) };
            tracing::info!(
                event = "ocr_overlay_quit_forwarded",
                code,
                "结束框选并将退出请求交还托盘"
            );
            return Ok(false);
        }
        if msg.hwnd == hwnd && msg.message == WM_DONE {
            return Ok(msg.wParam == 1 && !cancelled.load(Ordering::Acquire));
        }
        window.dispatch(&msg);
    }
}

fn finish_selection(
    frame: &CaptureFrame,
    rect: Option<RECT>,
    submitted: Result<bool, String>,
    perf_parent: &tracing::Span,
) -> Result<SelectedImage, String> {
    let Some(rect) = completed_selection(rect, submitted?) else {
        return Ok(None);
    };
    crop_selection(frame, rect, perf_parent).map(|image| image.map(|image| (image, frame.work)))
}

/// 纯裁剪：选区钳制到冻结帧范围，任一边小于八像素视为取消，
/// BGRA 行主序转 BGR。维度已在建窗前校验为正数。
pub(super) fn crop_selection(
    frame: &CaptureFrame,
    rect: RECT,
    perf_parent: &tracing::Span,
) -> Result<Option<BgrImage>, String> {
    #[cfg(not(feature = "perf-tracing"))]
    let _ = perf_parent;
    let frame_width = i32::try_from(frame.width).map_err(|_| error("框选宽度无效"))?;
    let frame_height = i32::try_from(frame.height).map_err(|_| error("框选高度无效"))?;
    let x0 = usize::try_from(rect.left.clamp(0, frame_width)).map_err(|_| error("框选位置无效"))?;
    let y0 = usize::try_from(rect.top.clamp(0, frame_height)).map_err(|_| error("框选位置无效"))?;
    let x1 =
        usize::try_from(rect.right.clamp(0, frame_width)).map_err(|_| error("框选位置无效"))?;
    let y1 =
        usize::try_from(rect.bottom.clamp(0, frame_height)).map_err(|_| error("框选位置无效"))?;
    if x1.saturating_sub(x0) < 8 || y1.saturating_sub(y0) < 8 {
        return Ok(None);
    }
    let width = x1 - x0;
    let height = y1 - y0;
    #[cfg(feature = "perf-tracing")]
    let _crop_perf_guard = tracing::info_span!(
        target: "perf",
        parent: perf_parent,
        "snap_selection_crop",
        width,
        height
    )
    .entered();
    let mut bgr = Vec::with_capacity(width * height * 3);
    for y in y0..y1 {
        let start = (y * frame.width + x0) * 4;
        for pixel in frame.bgra[start..start + width * 4].as_chunks::<4>().0 {
            bgr.extend_from_slice(&pixel[..3]);
        }
    }
    BgrImage::from_vec(width, height, bgr)
        .map(Some)
        .map_err(|_| error("裁剪图像无效"))
}

#[cfg(test)]
#[path = "overlay/native_tests.rs"]
mod native_tests;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{crop_selection, point_from_lparam, selection};
    use crate::capture_win::CaptureFrame;
    use windows_sys::Win32::Foundation::{POINT, RECT};

    pub(super) fn frame(width: usize, height: usize) -> CaptureFrame {
        let mut bgra = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                bgra.extend_from_slice(&[
                    u8::try_from(x).unwrap_or(u8::MAX),
                    u8::try_from(y).unwrap_or(u8::MAX),
                    200,
                    7,
                ]);
            }
        }
        CaptureFrame {
            width,
            height,
            origin: (0, 0),
            work: (
                0,
                0,
                i32::try_from(width).unwrap_or(i32::MAX),
                i32::try_from(height).unwrap_or(i32::MAX),
            ),
            bgra,
        }
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn lparam_decodes_signed_16bit_coordinates() {
        let encode = |x: i16, y: i16| {
            isize::try_from(u32::from(x.cast_unsigned()) | (u32::from(y.cast_unsigned()) << 16))
                .unwrap()
        };
        assert_eq!(
            (
                point_from_lparam(encode(0, 0)).x,
                point_from_lparam(encode(0, 0)).y
            ),
            (0, 0)
        );
        let negative = point_from_lparam(encode(-10, 60));
        assert_eq!((negative.x, negative.y), (-10, 60));
        let both_negative = point_from_lparam(encode(-5, -7));
        assert_eq!((both_negative.x, both_negative.y), (-5, -7));
    }

    #[test]
    fn selection_normalizes_every_drag_direction() {
        for (a, b) in [
            (POINT { x: 100, y: 60 }, POINT { x: 20, y: 10 }),
            (POINT { x: 20, y: 10 }, POINT { x: 100, y: 60 }),
        ] {
            let normalized = selection(a, b);
            assert_eq!(
                (
                    normalized.left,
                    normalized.top,
                    normalized.right,
                    normalized.bottom
                ),
                (20, 10, 100, 60)
            );
        }
    }

    #[test]
    fn crop_drops_alpha_and_keeps_bgr_order() {
        let frame = frame(240, 180);
        let cropped = crop_selection(&frame, rect(20, 10, 100, 60), &tracing::Span::none())
            .unwrap()
            .unwrap();
        assert_eq!((cropped.width(), cropped.height()), (80, 50));
        // 第一行第一像素：源 (20,10) 的 BGR 即 [20, 10, 200]，alpha 7 被丢弃。
        assert_eq!(&cropped.bgr_pixels()[..3], &[20, 10, 200]);
        // 最后一像素：源 (99,59)。
        let last_pixel = ((49 * 80) + 79) * 3;
        assert_eq!(
            &cropped.bgr_pixels()[last_pixel..last_pixel + 3],
            &[99, 59, 200]
        );
    }

    #[test]
    fn crop_clamps_drag_outside_frame_edges() {
        let frame = frame(240, 180);
        let cropped = crop_selection(&frame, rect(-10, -20, 250, 190), &tracing::Span::none())
            .unwrap()
            .unwrap();
        assert_eq!((cropped.width(), cropped.height()), (240, 180));
        assert_eq!(&cropped.bgr_pixels()[..3], &[0, 0, 200]);
    }

    #[test]
    fn crop_rejects_selections_smaller_than_eight_pixels() {
        let frame = frame(240, 180);
        assert!(
            crop_selection(&frame, rect(20, 10, 27, 60), &tracing::Span::none())
                .unwrap()
                .is_none()
        );
        assert!(
            crop_selection(&frame, rect(20, 10, 100, 17), &tracing::Span::none())
                .unwrap()
                .is_none()
        );
        assert!(
            crop_selection(&frame, rect(20, 10, 28, 18), &tracing::Span::none())
                .unwrap()
                .is_some()
        );
    }
}
