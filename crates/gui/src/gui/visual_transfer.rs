//! 前台窗口拥有且只拥有一个视觉接收任务。画面只在后台线程的选区缓冲中短暂驻留。
use super::{
    ui_pump::PumpView, ui_state::take_close_after_if_idle, AppWindow, ComponentHandle, State,
};
use jchtools_visual_transfer::{
    Cancellation, Error, Image, Progress, Receiver, Update, MIN_DECODE_SIZE,
};
use slint::{
    winit_030::{
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
        WinitWindowAccessor,
    },
    Timer, TimerMode,
};
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    io,
    mem::size_of,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    rc::Rc,
    sync::{mpsc, Arc, LazyLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EndPaint,
        EnumDisplayMonitors, FillRect, FrameRect, GetDC, GetMonitorInfoW, GetStockObject,
        InvalidateRect, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLACK_BRUSH,
        CAPTUREBLT, DIB_RGB_COLORS, HBITMAP, HDC, HMONITOR, MONITORINFO, PAINTSTRUCT, SRCCOPY,
        WHITE_BRUSH,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE},
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos,
            GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, LoadCursorW, RegisterClassW,
            SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
            ShowWindow, CREATESTRUCTW, GWLP_USERDATA, IDC_CROSS, LWA_ALPHA, SM_CXVIRTUALSCREEN,
            SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOSIZE,
            SWP_NOZORDER, SW_HIDE, SW_SHOW, SW_SHOWMINNOACTIVE, WM_ACTIVATE, WM_CAPTURECHANGED,
            WM_CLOSE, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCREATE,
            WM_PAINT, WM_RBUTTONDOWN, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_POPUP,
        },
    },
};

const FRAME_INTERVAL: Duration = Duration::from_millis(50);
const UI_INTERVAL: Duration = Duration::from_millis(40);
const REPORT_INTERVAL: Duration = Duration::from_millis(250);
const STALLED: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Region {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

impl Region {
    fn from_rect(rect: RECT) -> Self {
        Self { left: rect.left, top: rect.top, width: rect.right - rect.left, height: rect.bottom - rect.top }
    }

    fn right(self) -> i32 { self.left + self.width }
    fn bottom(self) -> i32 { self.top + self.height }

    fn between(start: POINT, end: POINT) -> Self {
        Self { left: start.x.min(end.x), top: start.y.min(end.y), width: (end.x - start.x).abs(), height: (end.y - start.y).abs() }
    }

    fn intersects(self, other: Self) -> bool {
        self.left < other.right() && self.right() > other.left
            && self.top < other.bottom() && self.bottom() > other.top
    }
}

/// 可行位置一定出现在选区的某一侧；在该侧尽量留在原位置。
fn avoid(selected: Region, window: Region, work_areas: &[Region]) -> Option<(i32, i32)> {
    if !window.intersects(selected) {
        return Some((window.left, window.top));
    }
    let mut best: Option<(i64, (i32, i32))> = None;
    for &work in work_areas {
        for (left, top, right, bottom) in [
            (work.left, work.top, work.right(), selected.top.min(work.bottom())),
            (work.left, selected.bottom().max(work.top), work.right(), work.bottom()),
            (work.left, work.top, selected.left.min(work.right()), work.bottom()),
            (selected.right().max(work.left), work.top, work.right(), work.bottom()),
        ] {
            let (max_x, max_y) = (right - window.width, bottom - window.height);
            if left > max_x || top > max_y {
                continue;
            }
            let x = window.left.clamp(left, max_x);
            let y = window.top.clamp(top, max_y);
            let dx = i64::from(x) - i64::from(window.left);
            let dy = i64::from(y) - i64::from(window.top);
            let distance = dx * dx + dy * dy;
            if best.is_none_or(|(d, _)| distance < d) {
                best = Some((distance, (x, y)));
            }
        }
    }
    best.map(|(_, point)| point)
}

fn main_window(ui: &AppWindow) -> Option<HWND> {
    ui.window().with_winit_window(|window| match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as HWND),
        _ => None,
    }).flatten()
}

fn show_window(hwnd: HWND, command: i32) {
    // SAFETY: 调用者在拥有该窗口的界面线程上使用有效句柄。
    unsafe { ShowWindow(hwnd, command) };
}

unsafe extern "system" fn collect_work_area(monitor: HMONITOR, _dc: HDC, _rect: *mut RECT, data: LPARAM) -> i32 {
    let mut info = MONITORINFO { cbSize: u32::try_from(size_of::<MONITORINFO>()).unwrap_or_default(), ..MONITORINFO::default() };
    // SAFETY: monitor 来自枚举器，info 指向可写结构，结构大小已初始化。
    if unsafe { GetMonitorInfoW(monitor, &raw mut info) } != 0 {
        // SAFETY: 枚举同步执行，data 是此次调用持有的区域列表独占引用。
        unsafe { &mut *(data as *mut Vec<Region>) }.push(Region::from_rect(info.rcWork));
    }
    1
}

fn reveal_main(hwnd: HWND, selection: Region) {
    let mut rect = RECT::default();
    // SAFETY: 当前界面线程拥有 hwnd，rect 可写。
    if unsafe { GetWindowRect(hwnd, &raw mut rect) } == 0 {
        show_window(hwnd, SW_SHOWMINNOACTIVE);
        return;
    }
    let window = Region::from_rect(rect);
    let mut work_areas = Vec::<Region>::new();
    if selection.intersects(window) {
        // SAFETY: 同步枚举所有显示器，回调数据在调用返回前保持有效。
        unsafe { EnumDisplayMonitors(null_mut(), null(), Some(collect_work_area), &raw mut work_areas as LPARAM) };
    }
    let Some((x, y)) = avoid(selection, window, &work_areas) else {
        show_window(hwnd, SW_SHOWMINNOACTIVE);
        return;
    };
    if (x, y) != (window.left, window.top) {
        // SAFETY: hwnd 是同线程窗口，只修改它在物理桌面上的位置。
        let moved = unsafe { SetWindowPos(hwnd, null_mut(), x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER) } != 0;
        // SAFETY: DPI 切换可能同步改变窗口尺寸，重新读取同线程窗口的实际矩形。
        let measured = unsafe { GetWindowRect(hwnd, &raw mut rect) } != 0;
        if !moved || !measured || Region::from_rect(rect).intersects(selection) {
            show_window(hwnd, SW_SHOWMINNOACTIVE);
            return;
        }
    }
    show_window(hwnd, SW_SHOW);
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Selection {
    #[default]
    Pending,
    Cancelled,
    TooSmall(Region),
    Selected(Region),
}

impl Selection {
    fn finish(area: Region) -> Self {
        let shorter = usize::try_from(area.width.min(area.height)).unwrap_or_default();
        if shorter < MIN_DECODE_SIZE {
            Self::TooSmall(area)
        } else {
            Self::Selected(area)
        }
    }
}

#[derive(Default)]
struct Drag {
    start: Cell<Option<POINT>>,
    current: Cell<Region>,
    selection: Cell<Selection>,
}

struct Selector {
    hwnd: HWND,
    main: HWND,
    drag: Box<Drag>,
}

impl Selector {
    fn show(main: HWND) -> io::Result<Self> {
        const CLASS: *const u16 = windows_sys::w!("JchToolsVisualTransferSelection");
        static REGISTERED: LazyLock<io::Result<()>> = LazyLock::new(|| {
            // SAFETY: 空名称取得本进程主模块，不增加引用计数。
            let instance = unsafe { GetModuleHandleW(null()) };
            // SAFETY: IDC_CROSS 是预定义系统光标，无需实例句柄。
            let cursor = unsafe { LoadCursorW(null_mut(), IDC_CROSS) };
            let class = WNDCLASSW { lpfnWndProc: Some(select_window_proc), hInstance: instance, hCursor: cursor, lpszClassName: CLASS, ..WNDCLASSW::default() };
            // SAFETY: class 及其零结尾名称在调用中有效。后续任务复用同一窗口类。
            if unsafe { RegisterClassW(&raw const class) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
        REGISTERED.as_ref().map_err(|error| io::Error::other(error.to_string()))?;
        // SAFETY: 空名称取得注册上述窗口类的主模块。
        let instance = unsafe { GetModuleHandleW(null()) };
        // SAFETY: 在界面线程查询物理虚拟屏幕的范围。
        let metric = |index| unsafe { GetSystemMetrics(index) };
        let desktop = Region { left: metric(SM_XVIRTUALSCREEN), top: metric(SM_YVIRTUALSCREEN), width: metric(SM_CXVIRTUALSCREEN), height: metric(SM_CYVIRTUALSCREEN) };
        let drag = Box::<Drag>::default();
        // SAFETY: Box 中的状态地址稳定，窗口在 Selector::drop 中先于状态销毁；创建消息同步使用它。
        let hwnd = unsafe {
            CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, CLASS, null(), WS_POPUP,
                desktop.left, desktop.top, desktop.width, desktop.height, null_mut(), null_mut(), instance, std::ptr::from_ref(drag.as_ref()).cast::<c_void>())
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let selector = Self { hwnd, main, drag };
        // SAFETY: hwnd 是此线程新建的分层框选窗口。
        if unsafe { SetLayeredWindowAttributes(hwnd, 0, 105, LWA_ALPHA) } == 0 {
            return Err(io::Error::last_os_error());
        }
        show_window(hwnd, SW_SHOW);
        // SAFETY: 用户点击触发框选，前台进程将键盘焦点移给自己的框选窗口。
        unsafe { SetForegroundWindow(hwnd) };
        show_window(main, SW_HIDE);
        Ok(selector)
    }
}

impl Drop for Selector {
    fn drop(&mut self) {
        // SAFETY: Selector 与窗口同在界面线程；同步销毁时 drag 仍有效。
        unsafe { DestroyWindow(self.hwnd) };
    }
}

fn mouse_point(hwnd: HWND) -> Option<POINT> {
    let mut cursor = POINT::default();
    let mut bounds = RECT::default();
    // SAFETY: cursor 是可写的物理屏幕坐标。
    if unsafe { GetCursorPos(&raw mut cursor) } == 0 {
        return None;
    }
    // SAFETY: hwnd 是正在处理消息的框选窗口，bounds 可写。
    if unsafe { GetWindowRect(hwnd, &raw mut bounds) } == 0 {
        return None;
    }
    Some(POINT { x: cursor.x.clamp(bounds.left, bounds.right), y: cursor.y.clamp(bounds.top, bounds.bottom) })
}

fn paint_selector(hwnd: HWND, current: Region) {
    let mut paint = PAINTSTRUCT::default();
    // SAFETY: 当前正在处理 hwnd 的绘制消息；paint 在 EndPaint 前有效。
    let dc = unsafe { BeginPaint(hwnd, &raw mut paint) };
    let mut client = RECT::default();
    // SAFETY: hwnd 正在处理本次绘制，client 是可写矩形。
    unsafe { GetClientRect(hwnd, &raw mut client) };
    // SAFETY: 系统画刷由系统拥有。
    let backdrop = unsafe { GetStockObject(BLACK_BRUSH) };
    // SAFETY: 使用本次绘制的 DC 和有效系统画刷。
    unsafe { FillRect(dc, &raw const client, backdrop) };
    if current.width != 0 && current.height != 0 {
        let mut bounds = RECT::default();
        // SAFETY: hwnd 正在处理本次绘制，bounds 可写。
        unsafe { GetWindowRect(hwnd, &raw mut bounds) };
        let outline = RECT { left: current.left - bounds.left, top: current.top - bounds.top,
            right: current.right() - bounds.left, bottom: current.bottom() - bounds.top };
        // SAFETY: 系统画刷由系统拥有。
        let brush = unsafe { GetStockObject(WHITE_BRUSH) };
        // SAFETY: outline、brush 及当前绘制 DC 在本次调用中有效。
        unsafe { FrameRect(dc, &raw const outline, brush) };
    }
    // SAFETY: 与本次 BeginPaint 配对。
    unsafe { EndPaint(hwnd, &raw const paint) };
}

unsafe extern "system" fn select_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        // SAFETY: WM_NCCREATE 按 Win32 合同提供有效 CREATESTRUCTW。
        let created = unsafe { &*(lparam as *const CREATESTRUCTW) };
        // SAFETY: lpCreateParams 来自 Selector::show，指向窗口生命周期内有效的 Drag。
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, created.lpCreateParams as isize) };
        return 1;
    }
    // SAFETY: 此类窗口的用户数据要么尚未初始化，要么是 Selector 持有的 Drag。
    let data = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Drag;
    // SAFETY: 非空指针在消息处理期间有效；状态使用 Cell 支持重入消息。
    if let Some(drag) = unsafe { data.as_ref() } {
        let active = drag.selection.get() == Selection::Pending;
        match message {
            WM_CLOSE | WM_RBUTTONDOWN if active => drag.selection.set(Selection::Cancelled),
            // 一旦失去焦点，不截取其他程序或系统接管的鼠标操作。
            WM_ACTIVATE if wparam & 0xffff == 0 && active => drag.selection.set(Selection::Cancelled),
            WM_KEYDOWN if wparam == usize::from(VK_ESCAPE) && active => drag.selection.set(Selection::Cancelled),
            WM_LBUTTONDOWN if active => {
                drag.start.set(mouse_point(hwnd));
                // SAFETY: 鼠标按下时本窗口取得拖动捕获，松开时释放。
                unsafe { SetCapture(hwnd) };
            }
            WM_MOUSEMOVE if active => {
                if let (Some(start), Some(end)) = (drag.start.get(), mouse_point(hwnd)) {
                    drag.current.set(Region::between(start, end));
                    // SAFETY: hwnd 正在处理拖动，刷新对应的框选窗口。
                    unsafe { InvalidateRect(hwnd, null(), 0) };
                }
            }
            WM_LBUTTONUP if active => {
                if let (Some(start), Some(end)) = (drag.start.take(), mouse_point(hwnd)) {
                    let area = Region::between(start, end);
                    drag.selection.set(Selection::finish(area));
                }
                // SAFETY: 清除当前线程前面为框选设置的鼠标捕获。
                unsafe { ReleaseCapture() };
            }
            WM_CAPTURECHANGED => {
                drag.start.set(None);
                drag.current.set(Region::default());
                // SAFETY: hwnd 正在处理拖动结束，擦除上一次的框线。
                unsafe { InvalidateRect(hwnd, null(), 0) };
            }
            WM_PAINT => paint_selector(hwnd, drag.current.get()),
            // WM_CLOSE 不允许默认销毁；Selector 负责唯一一次销毁。
            WM_CLOSE => (),
            _ => {
                // SAFETY: 对未处理消息转发原生默认窗口过程。
                return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
            }
        }
        return 0;
    }
    // SAFETY: 创建前的消息没有用户数据，交给原生默认窗口过程。
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

struct ScreenCapture {
    area: Region,
    dc: HDC,
    bitmap: HBITMAP,
    pixels: *const u8,
    width: usize,
    height: usize,
    stride: usize,
    unavailable: bool,
    next: Instant,
}

impl ScreenCapture {
    fn new(area: Region) -> io::Result<Self> {
        let width = usize::try_from(area.width).map_err(io::Error::other)?;
        let height = usize::try_from(area.height).map_err(io::Error::other)?;
        // SAFETY: 空设备句柄创建与当前屏幕兼容、仅属于工作线程的内存 DC。
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        if dc.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut capture = Self { area, dc, bitmap: null_mut(), pixels: null(), width, height, stride: width * 4, unavailable: false, next: Instant::now() };
        let mut pixels = null_mut();
        let bitmap_info = BITMAPINFO { bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or_default(), biWidth: area.width,
            biHeight: -area.height, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB, ..BITMAPINFOHEADER::default()
        }, ..BITMAPINFO::default() };
        // SAFETY: 使用有效 DC、已初始化的 32 位顶向下 DIB 描述及可写指针，系统分配位图内存。
        capture.bitmap = unsafe { CreateDIBSection(dc, &raw const bitmap_info, DIB_RGB_COLORS, &raw mut pixels, null_mut(), 0) };
        if capture.bitmap.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: DC 与位图均由 capture 持有，从未选入其他 DC。
        if unsafe { SelectObject(dc, capture.bitmap) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        capture.pixels = pixels.cast();
        Ok(capture)
    }
}

trait FrameSource {
    fn read(&mut self) -> Option<Image<'_>>;
}

impl FrameSource for ScreenCapture {
    fn read(&mut self) -> Option<Image<'_>> {
        let wait = self.next.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            thread::sleep(wait);
        }
        self.next = Instant::now() + FRAME_INTERVAL;
        // SAFETY: 获取本线程的可见桌面 DC，不读取被覆盖的应用窗口或采用替代采集路径。
        let screen = unsafe { GetDC(null_mut()) };
        let error = if screen.is_null() {
            Some(("GetDC", io::Error::last_os_error()))
        } else {
            // SAFETY: 源 DC 来自本线程；目标 DC 与选区尺寸对应的 DIB 都有效。
            let copied = unsafe { BitBlt(self.dc, 0, 0, self.area.width, self.area.height, screen, self.area.left, self.area.top, SRCCOPY | CAPTUREBLT) };
            let copy_error = (copied == 0).then(|| ("BitBlt", io::Error::last_os_error()));
            // SAFETY: GDI 批处理完成后才直接读取 DIB 中的像素。
            let flushed = unsafe { windows_sys::Win32::Graphics::Gdi::GdiFlush() };
            // SAFETY: 对称释放本线程取得的桌面 DC。
            unsafe { ReleaseDC(null_mut(), screen) };
            copy_error.or_else(|| (flushed == 0).then(|| ("GdiFlush", io::ErrorKind::Other.into())))
        };
        if let Some((stage, error)) = error {
            if !self.unavailable {
                tracing::warn!(%stage, %error, "视觉传输暂时无法读取所选桌面区域，保留接收进度");
            }
            self.unavailable = true;
            return None;
        }
        if std::mem::take(&mut self.unavailable) {
            tracing::info!("视觉传输桌面采集恢复");
        }
        // SAFETY: 位图尺寸与步幅在创建时确定，GDI 已同步，返回借用不能跨越下次写入。
        let pixels = unsafe { std::slice::from_raw_parts(self.pixels, self.stride * self.height) };
        Image::bgra(self.width, self.height, self.stride, pixels)
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        // SAFETY: 先删除自有内存 DC，解除其中对位图的引用。
        unsafe { DeleteDC(self.dc) };
        if !self.bitmap.is_null() {
            // SAFETY: 位图仅选入自有 DC，该 DC 已销毁。
            unsafe { DeleteObject(self.bitmap) };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase { Waiting, Receiving, Verifying, Saving }

impl Phase {
    fn text(self) -> &'static str {
        match self {
            Self::Waiting => "等待可识别画面",
            Self::Receiving => "正在接收",
            Self::Verifying => "校验中",
            Self::Saving => "保存中",
        }
    }
}

#[derive(Default)]
struct Amount {
    name: String,
    received: usize,
    total: usize,
    rate: Option<f64>,
    remaining: Option<Duration>,
}

impl From<Progress<'_>> for Amount {
    fn from(progress: Progress<'_>) -> Self {
        Self { name: progress.name.into(), received: progress.received, total: progress.total,
            rate: progress.bytes_per_second, remaining: progress.remaining }
    }
}

enum Message {
    Progress(Phase, Option<Amount>),
    Finished(Outcome),
}

enum Outcome {
    Saved(PathBuf),
    Failed(String),
    Stopped,
}

impl Outcome {
    fn received(result: Result<PathBuf, Error>, stop: &Cancellation) -> Self {
        match result {
            Ok(path) => Self::Saved(path),
            Err(Error::Cancelled) => Self::Stopped,
            Err(error) => {
                stop.finish_failed();
                Self::Failed(error.to_string())
            }
        }
    }
}

fn receive(
    directory: &Path,
    stop: &Cancellation,
    mut source: impl FrameSource,
    clock: impl Fn() -> Instant,
    mut publish: impl FnMut(Message),
) -> Result<PathBuf, Error> {
    let mut receiver = Receiver::new();
    let mut phase = Phase::Waiting;
    let mut last_new = None;
    let mut reported = clock();
    loop {
        if stop.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let image = source.read();
        let now = clock();
        let update = match image {
            Some(image) => receiver.ingest(image, now)?,
            None => Update::Unreadable,
        };
        if matches!(update, Update::Received | Update::Complete) {
            last_new = Some(now);
        }
        let next_phase = if update == Update::Complete {
            Phase::Verifying
        } else if last_new.is_some_and(|last| now.saturating_duration_since(last) < STALLED) {
            Phase::Receiving
        } else {
            Phase::Waiting
        };
        if next_phase != phase || now.saturating_duration_since(reported) >= REPORT_INTERVAL {
            let mut progress = receiver.progress(now).map(Amount::from);
            if next_phase == Phase::Waiting {
                if let Some(progress) = &mut progress {
                    progress.remaining = None;
                    progress.rate = None;
                }
            }
            if next_phase != phase {
                tracing::info!(status = next_phase.text(), "视觉传输进入新阶段");
                phase = next_phase;
            }
            publish(Message::Progress(next_phase, progress));
            reported = now;
        }
        if update == Update::Complete {
            break;
        }
    }
    // 采集资源在校验及磁盘写入前释放。
    drop(source);
    let verified = receiver.verify(stop)?;
    tracing::info!(status = Phase::Saving.text(), "视觉传输进入新阶段");
    publish(Message::Progress(Phase::Saving, None));
    verified.save(directory, stop)
}

struct Worker {
    stop: Arc<Cancellation>,
    results: mpsc::Receiver<Message>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn spawn(area: Region, directory: PathBuf) -> io::Result<Self> {
        let stop = Arc::new(Cancellation::new());
        let worker_stop = Arc::clone(&stop);
        let (send, results) = mpsc::channel();
        let thread = thread::Builder::new().name("visual-transfer".into()).spawn(move || {
            let terminal = match ScreenCapture::new(area) {
                Ok(capture) => {
                    let result = receive(&directory, &worker_stop, capture, Instant::now, |message| {
                        let _ = send.send(message);
                    });
                    Outcome::received(result, &worker_stop)
                }
                Err(error) => {
                    worker_stop.finish_failed();
                    Outcome::Failed(format!("无法启动桌面采集：{error}"))
                }
            };
            match &terminal {
                Outcome::Saved(path) => tracing::info!(path = %path.display(), "视觉传输保存成功"),
                Outcome::Failed(error) => tracing::warn!(%error, "视觉传输接收失败"),
                Outcome::Stopped => tracing::info!("视觉传输已停止，未发布成品"),
            }
            let _ = send.send(Message::Finished(terminal));
        })?;
        Ok(Self { stop, results, thread: Some(thread) })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn show_amount(ui: &AppWindow, amount: Option<&Amount>) {
    let Some(amount) = amount else {
        ui.set_visual_transfer_file_name("—".into());
        ui.set_visual_transfer_progress(0.0);
        ui.set_visual_transfer_percent("—".into());
        ui.set_visual_transfer_amount("—".into());
        ui.set_visual_transfer_rate("—".into());
        ui.set_visual_transfer_eta("—".into());
        return;
    };
    let received = u64::try_from(amount.received).unwrap_or_default();
    let total = u64::try_from(amount.total).unwrap_or_default();
    let points = (received * 10_000).checked_div(total)
        .map_or(10_000, |points| u16::try_from(points).unwrap_or_default());
    ui.set_visual_transfer_file_name(amount.name.as_str().into());
    ui.set_visual_transfer_progress(f32::from(points) / 10_000.0);
    ui.set_visual_transfer_percent(format!("{}.{:02}%", points / 100, points % 100).into());
    ui.set_visual_transfer_amount(format!("{} / {} 字节", amount.received, amount.total).into());
    ui.set_visual_transfer_rate(amount.rate.map_or_else(|| "—".into(), |rate| format!("{:.1} KB/s", rate / 1_000.0)).into());
    ui.set_visual_transfer_eta(amount.remaining.map_or_else(|| "—".into(), |time| {
        let seconds = time.as_secs() + u64::from(time.subsec_nanos() != 0);
        format!("{}:{:02}:{:02}", seconds / 3600, (seconds / 60) % 60, seconds % 60)
    }).into());
}

fn show_path(ui: &AppWindow, path: Option<&Path>) {
    ui.set_visual_transfer_save_path(path.map_or_else(|| "—".into(), |path| path.display().to_string()).into());
}

fn failure(ui: &AppWindow, detail: &str) {
    tracing::warn!(%detail, "视觉传输失败");
    ui.set_visual_transfer_status(format!("失败：{detail}").into());
}

pub(super) fn close_after_transfer(ui: &impl PumpView, state: &RefCell<State>) {
    if take_close_after_if_idle(ui, state) {
        ui.quit();
    }
}

enum Job { Selecting(Selector), Receiving(Worker) }

pub(super) struct Controller {
    state: Rc<RefCell<State>>,
    timer: Timer,
    directory: Option<PathBuf>,
    job: RefCell<Option<Job>>,
}

impl Controller {
    fn start(&self, ui: &AppWindow) -> bool {
        if super::exit_paused() || super::exit_stopping() || self.state.borrow().close_after || self.job.borrow().is_some() {
            return false;
        }
        if self.directory.is_none() {
            failure(ui, "无法定位系统下载目录");
            return false;
        }
        let Some(hwnd) = main_window(ui) else {
            failure(ui, "无法取得工具箱窗口");
            return false;
        };
        match Selector::show(hwnd) {
            Ok(selector) => {
                tracing::info!("视觉传输开始框选");
                self.job.replace(Some(Job::Selecting(selector)));
                ui.set_visual_transfer_active(true);
                true
            }
            Err(error) => {
                failure(ui, &format!("无法打开框选窗口：{error}"));
                false
            }
        }
    }

    fn stop(&self, ui: &AppWindow) {
        let selecting = match self.job.borrow().as_ref() {
            Some(Job::Selecting(selector)) => {
                selector.drag.selection.set(Selection::Cancelled);
                true
            }
            Some(Job::Receiving(worker)) if worker.stop.cancel() => {
                ui.set_visual_transfer_status("正在停止".into());
                false
            }
            _ => false,
        };
        if selecting {
            self.poll(ui);
        }
    }

    fn poll(&self, ui: &AppWindow) {
        if super::exit_stopping() {
            match self.job.borrow().as_ref() {
                Some(Job::Receiving(worker)) => {
                    worker.stop.cancel();
                }
                Some(Job::Selecting(selector)) => selector.drag.selection.set(Selection::Cancelled),
                None => (),
            }
        }
        let mut job = self.job.borrow_mut();
        match job.take() {
            Some(Job::Selecting(selector)) => {
                let selection = selector.drag.selection.get();
                if selection == Selection::Pending {
                    *job = Some(Job::Selecting(selector));
                    return;
                }
                let main = selector.main;
                drop(selector);
                if let (Selection::Selected(area), Some(directory)) = (selection, self.directory.as_ref()) {
                    reveal_main(main, area);
                    tracing::info!(?area, path = %directory.display(), "视觉传输开始连续采集选区");
                    show_path(ui, Some(directory));
                    ui.set_visual_transfer_can_open_directory(false);
                    show_amount(ui, None);
                    ui.set_visual_transfer_status(Phase::Waiting.text().into());
                    match Worker::spawn(area, directory.clone()) {
                        Ok(worker) => {
                            *job = Some(Job::Receiving(worker));
                            return;
                        }
                        Err(error) => failure(ui, &format!("无法启动接收线程：{error}")),
                    }
                } else {
                    show_window(main, SW_SHOW);
                    if let Selection::TooSmall(area) = selection {
                        tracing::warn!(?area, minimum = MIN_DECODE_SIZE, "视觉传输选区过小，未启动采集");
                        ui.set_visual_transfer_status(format!("选区宽高至少各 {MIN_DECODE_SIZE} 像素，请重新框选").into());
                    } else {
                        tracing::info!("视觉传输取消框选，未读取桌面像素");
                    }
                }
            }
            Some(Job::Receiving(worker)) => loop {
                match worker.results.try_recv() {
                    Ok(Message::Progress(phase, amount)) => {
                        if let Some(amount) = &amount {
                            show_amount(ui, Some(amount));
                        }
                        if !worker.stop.is_cancelled() {
                            ui.set_visual_transfer_status(phase.text().into());
                        }
                    }
                    Ok(Message::Finished(Outcome::Saved(path))) => {
                        show_path(ui, Some(&path));
                        ui.set_visual_transfer_can_open_directory(true);
                        ui.set_visual_transfer_status("成功".into());
                        break;
                    }
                    Ok(Message::Finished(Outcome::Stopped)) => {
                        ui.set_visual_transfer_status("已停止".into());
                        break;
                    }
                    Ok(Message::Finished(Outcome::Failed(error))) => {
                        ui.set_visual_transfer_status(format!("失败：{error}").into());
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        failure(ui, "接收线程意外结束");
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        *job = Some(Job::Receiving(worker));
                        return;
                    }
                }
            },
            None => (),
        }
        drop(job);
        self.timer.stop();
        ui.set_visual_transfer_active(false);
        close_after_transfer(ui, &self.state);
    }

    fn open_directory(&self, ui: &AppWindow) {
        if !ui.get_visual_transfer_can_open_directory() {
            return;
        }
        if let Some(directory) = self.directory.as_ref() {
            tracing::info!(path = %directory.display(), "视觉传输打开保存目录");
            if let Err(error) = open::that(directory) {
                tracing::warn!(%error, path = %directory.display(), "视觉传输无法打开保存目录");
                ui.set_visual_transfer_status(format!("成功；无法打开保存目录：{error}").into());
            }
        }
    }
}

pub(super) fn wire(ui: &AppWindow, state: Rc<RefCell<State>>) -> Rc<Controller> {
    let directory = directories_next::UserDirs::new().and_then(|dirs| dirs.download_dir().map(|dir| dir.join("视觉传输")));
    let control = Rc::new(Controller { state, timer: Timer::default(), directory, job: RefCell::new(None) });
    show_path(ui, control.directory.as_deref());
    show_amount(ui, None);
    ui.set_visual_transfer_status("等待框选".into());
    let weak_ui = ui.as_weak();
    let weak_control = Rc::downgrade(&control);
    ui.on_visual_transfer_start(move || {
        if let (Some(ui), Some(control)) = (weak_ui.upgrade(), weak_control.upgrade()) {
            if control.start(&ui) {
                let weak_control = Rc::downgrade(&control);
                let weak_ui = ui.as_weak();
                control.timer.start(TimerMode::Repeated, UI_INTERVAL, move || {
                    if let (Some(ui), Some(control)) = (weak_ui.upgrade(), weak_control.upgrade()) {
                        control.poll(&ui);
                    }
                });
            }
        }
    });
    let weak_ui = ui.as_weak();
    let weak_control = Rc::downgrade(&control);
    ui.on_visual_transfer_stop(move || {
        if let (Some(ui), Some(control)) = (weak_ui.upgrade(), weak_control.upgrade()) {
            control.stop(&ui);
        }
    });
    let weak_ui = ui.as_weak();
    let weak_control = Rc::downgrade(&control);
    ui.on_visual_transfer_open_directory(move || {
        if let (Some(ui), Some(control)) = (weak_ui.upgrade(), weak_control.upgrade()) {
            control.open_directory(&ui);
        }
    });
    control
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use jchtools_visual_transfer::{Sender, MATRIX_SIZE};

    struct Frames<'a> {
        frames: &'a [&'a [u8]],
        now: &'a Cell<Instant>,
    }

    impl FrameSource for Frames<'_> {
        fn read(&mut self) -> Option<Image<'_>> {
            let (frame, rest) = self.frames.split_first().unwrap();
            self.frames = rest;
            if rest.len() == 1 {
                self.now.set(self.now.get() + Duration::from_millis(500));
            }
            Image::gray(MATRIX_SIZE, MATRIX_SIZE, MATRIX_SIZE, frame)
        }
    }

    #[test]
    fn short_selection_requests_reselection_instead_of_starting_capture() {
        for (width, height) in [(100, 100), (192, 300), (300, 192), (1, 200)] {
            let area = Region {
                width,
                height,
                ..Region::default()
            };
            assert!(
                matches!(Selection::finish(area), Selection::TooSmall(actual) if actual == area)
            );
        }
        let area = Region {
            width: 193,
            height: 193,
            ..Region::default()
        };
        assert!(matches!(Selection::finish(area), Selection::Selected(actual) if actual == area));
    }

    #[test]
    fn rate_and_eta_include_the_wait_for_the_second_frame() {
        use jchtools_visual_transfer::PAYLOAD_BYTES;

        let directory = tempfile::tempdir().unwrap();
        let sender = Sender::new(b"a.bin", vec![1; 3 * PAYLOAD_BYTES]).unwrap();
        let frames = [
            sender.frame(0).unwrap(),
            sender.frame(1).unwrap(),
            sender.frame(2).unwrap(),
        ];
        let now = Cell::new(Instant::now());
        let source = Frames {
            frames: &[&frames[0], &frames[1], &frames[2]],
            now: &now,
        };
        let mut estimate = None;
        receive(
            directory.path(),
            &Cancellation::new(),
            source,
            || now.get(),
            |message| {
                if let Message::Progress(Phase::Receiving, Some(amount)) = message {
                    if amount.received == 2 * PAYLOAD_BYTES {
                        estimate = Some((amount.rate, amount.remaining));
                    }
                }
            },
        )
        .unwrap();
        let rate = f64::from(u32::try_from(2 * PAYLOAD_BYTES).unwrap());
        assert_eq!(
            estimate,
            Some((Some(rate), Some(Duration::from_millis(500))))
        );
    }

    #[test]
    fn places_window_on_another_monitor_or_minimizes_when_no_room() {
        let selected = Region { left: -700, top: 20, width: 700, height: 650 };
        let window = Region { left: -610, top: 50, width: 600, height: 550 };
        let left = Region { left: -800, top: 0, width: 800, height: 680 };
        let right = Region { left: 0, top: 0, width: 1000, height: 680 };
        assert_eq!(avoid(selected, window, &[left]), None);
        assert_eq!(avoid(selected, window, &[left, right]), Some((0, 50)));
        assert_eq!(avoid(selected, Region { left: 0, ..window }, &[left, right]), Some((0, 50)));
    }

    #[test]
    fn worker_finishes_on_complete_frame_and_reports_committed_path() {
        let directory = tempfile::tempdir().unwrap();
        let body = "视觉传输".as_bytes();
        std::fs::write(directory.path().join("message.txt"), b"existing").unwrap();
        let code = Sender::new(b"message.txt", body.to_vec()).unwrap().frame(0).unwrap();
        let blank = vec![128; MATRIX_SIZE * MATRIX_SIZE];
        let now = Cell::new(Instant::now());
        let source = Frames {
            frames: &[&blank, &code],
            now: &now,
        };
        let mut verifying = None;
        let stop = Cancellation::new();
        let path = receive(
            directory.path(),
            &stop,
            source,
            || now.get(),
            |message| {
                if let Message::Progress(Phase::Verifying, amount) = message {
                    verifying = amount.map(|amount| (amount.received, amount.total));
                }
            },
        )
        .unwrap();
        assert_eq!(verifying, Some((body.len(), body.len())));
        assert_eq!(path, directory.path().join("message (1).txt"));
        assert!(!stop.cancel());
        assert_eq!(std::fs::read(path).unwrap(), body);
        assert_eq!(std::fs::read(directory.path().join("message.txt")).unwrap(), b"existing");
    }

    #[test]
    fn completed_save_failure_wins_over_stop_before_ui_poll() {
        let directory = tempfile::tempdir().unwrap();
        let blocked = directory.path().join("视觉传输");
        std::fs::write(&blocked, b"existing").unwrap();
        let frame = Sender::new(b"new.txt", b"new".to_vec()).unwrap().frame(0).unwrap();
        let stop = Cancellation::new();
        let now = Cell::new(Instant::now());
        let source = Frames {
            frames: &[&frame],
            now: &now,
        };
        let result = receive(&blocked, &stop, source, || now.get(), |_| ());
        let outcome = Outcome::received(result, &stop);
        assert!(!stop.cancel());
        let Outcome::Failed(detail) = outcome else {
            panic!("终态失败不能被晚到的停止改写");
        };
        assert!(detail.contains("无法保存接收文件"));
        assert_eq!(std::fs::read(blocked).unwrap(), b"existing");
    }

    #[test]
    fn worker_stops_before_saving_if_cancelled_after_verification() {
        let directory = tempfile::tempdir().unwrap();
        let body = "视觉传输".as_bytes();
        let code = Sender::new(b"message.txt", body.to_vec()).unwrap().frame(0).unwrap();
        let stop = Cancellation::new();
        let mut phases = Vec::new();
        let now = Cell::new(Instant::now());
        let source = Frames {
            frames: &[&code],
            now: &now,
        };
        let result = receive(
            directory.path(),
            &stop,
            source,
            || now.get(),
            |message| {
                if let Message::Progress(phase, _) = message {
                    phases.push(phase);
                    if phase == Phase::Saving {
                        stop.cancel();
                    }
                }
            },
        );
        assert!(matches!(result, Err(Error::Cancelled)));
        assert_eq!(phases, [Phase::Verifying, Phase::Saving]);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
