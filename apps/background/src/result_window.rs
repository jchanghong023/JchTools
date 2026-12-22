//! Slint OCR 结果窗：物理工作区定位、布局保真文字和复制交互。
//! 设置窗与结果窗由同一份 Slint 文件编译，供独立后台服务使用。

use std::path::Path;
use std::sync::{Arc, OnceLock};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{fontique_012::fontique, ComponentHandle};

// Slint 生成代码在内部嵌入桩发射 todo!，并在生成的属性升级路径使用
// unwrap、生成大量对外不可达的 pub 项；与主窗口相同，仅隔离生成模块，
// 不放宽本文件的业务实现。
#[allow(
    clippy::unwrap_used,
    clippy::todo,
    unreachable_pub,
    single_use_lifetimes
)]
#[cfg(not(feature = "live"))]
mod generated_ui {
    slint::include_modules!();
}
#[cfg(not(feature = "live"))]
pub use generated_ui::*;
#[cfg(feature = "live")]
pub use jchtools_ui::{
    ProgressWindow, ResultWindow, SettingsWindow, SnapTheme, UpdatePromptWindow,
};

/// 结果窗句柄：持有 Slint 组件，Drop 时自动释放（清文本即清引用）。
pub struct ResultWindowHandle {
    inner: ResultWindow,
}

/// 首帧观察只保留性能上下文，不捕获识别正文；关闭前未绘制也记录明确终态。
#[cfg(feature = "perf-tracing")]
struct ResultFramePerf {
    task: Option<tracing::Span>,
    frame: Option<tracing::Span>,
}

#[cfg(feature = "perf-tracing")]
impl ResultFramePerf {
    fn finish(&mut self, result: &'static str, endpoint: &'static str) {
        if let Some(task) = self.task.take() {
            drop(self.frame.take());
            let _entered = task.enter();
            tracing::info!(
                target: "perf",
                event = "screenshot_result_presentation_done",
                result,
                endpoint,
                "截图结果窗口展示边界"
            );
        }
    }
}

#[cfg(feature = "perf-tracing")]
impl Drop for ResultFramePerf {
    fn drop(&mut self) {
        self.finish("not_rendered", "window_released");
    }
}

/// 展示结果窗的错误（去敏：不含截图内容或用户路径，O-30）。
#[derive(Debug)]
pub enum ResultWindowError {
    /// 等宽字体资产缺失或无法注册（O-21：不得静默降级）。
    FontUnavailable(String),
    /// 窗口创建失败。
    CreateFailed(String),
}

impl std::fmt::Display for ResultWindowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResultWindowError::FontUnavailable(m) => {
                write!(f, "结果窗等宽字体不可用：{m}")
            }
            ResultWindowError::CreateFailed(m) => write!(f, "结果窗创建失败：{m}"),
        }
    }
}

impl std::error::Error for ResultWindowError {}

/// 进程级字体注册状态（O-13）：后台重载模型时不重复注册同一份内置字体。
static FONT_REGISTERED: OnceLock<()> = OnceLock::new();

/// O-05/O-21：字体编入服务程序，新安装和登录自启均不依赖字体缓存。
pub(crate) const EMBEDDED_FONT: &[u8] =
    include_bytes!("../../../resources/fonts/NotoSansMonoCJKsc-Regular.otf");

/// 向 Slint 字体库注册内置等宽字体，同一进程只注册一次。
///
/// # Errors
/// 字体损坏或 Slint 后端初始化失败。
pub fn register_fonts(_font_dir: &Path) -> Result<(), ResultWindowError> {
    register_fonts_with(
        &FONT_REGISTERED,
        EMBEDDED_FONT,
        || {
            // 共享字体库依赖 Slint 平台上下文；先初始化后端。
            slint::spawn_local(std::future::ready(()))
                .map(|_| ())
                .map_err(|e| e.to_string())
        },
        slint::fontique_012::shared_collection,
    )
}

fn register_fonts_with(
    registered: &OnceLock<()>,
    bytes: &'static [u8],
    initialize: impl FnOnce() -> Result<(), String>,
    collection: impl FnOnce() -> fontique::Collection,
) -> Result<(), ResultWindowError> {
    jchtools_foundation::perf_span!("screenshot_result_fonts");
    if registered.get().is_some() {
        return Ok(());
    }
    initialize().map_err(|e| ResultWindowError::FontUnavailable(format!("窗口后端不可用：{e}")))?;
    // Blob 持有静态字节的引用，避免复制内置字体。
    let blob = fontique::Blob::new(Arc::new(bytes));
    if collection().register_fonts(blob, None).is_empty() {
        return Err(ResultWindowError::FontUnavailable("字体文件损坏".into()));
    }
    let _ = registered.set(());
    Ok(())
}

/// US 键盘布局 Shift+符号的反向映射表（O-14 热键录制）：Slint 录制到的
/// `event.text` 是布局映射后的符号（如 Shift+7 → "&"），而热键域（worker 的
/// `tray::parse_hotkey` 与主程序 gui.rs 同口径）只认未修饰的原键码，录制时必须
/// 把符号还原成原键，否则 Ctrl+Shift+7 之类组合会报「快捷键主键不支持」。
/// 左列为 Shift 修饰后的符号，右列为原键；共 21 对（数字行 10 + 其余 11）。
/// 主程序 gui.rs 侧维护同一张表，两边必须逐对一致。
const SHIFT_SYMBOL_BASE_KEYS: [(&str, &str); 21] = [
    ("!", "1"),
    ("@", "2"),
    ("#", "3"),
    ("$", "4"),
    ("%", "5"),
    ("^", "6"),
    ("&", "7"),
    ("*", "8"),
    ("(", "9"),
    (")", "0"),
    ("~", "`"),
    ("_", "-"),
    ("+", "="),
    ("{", "["),
    ("}", "]"),
    ("|", "\\"),
    (":", ";"),
    ("\"", "'"),
    ("<", ","),
    (">", "."),
    ("?", "/"),
];

/// 录制热键的主键归一化（O-14）：Shift 按下且字符命中上表时还原为原键；
/// Shift+字母（录制到的是大写字母）、无 Shift 的按键与命名键原样返回。
#[must_use]
pub fn normalize_shift_key(shift: bool, key: &str) -> String {
    if shift {
        if let Some((_, base)) = SHIFT_SYMBOL_BASE_KEYS
            .iter()
            .find(|(symbol, _)| *symbol == key)
        {
            return (*base).to_owned();
        }
    }
    key.to_owned()
}

/// 读取 Windows 当前用户的应用主题；非 Windows 后端保持浅色默认。
#[cfg(windows)]
fn system_theme_is_dark() -> bool {
    use windows_sys::Win32::System::Registry::RegGetValueW;
    system_theme_with(|root, path, name, flags, value, size| {
        // SAFETY: 两个字符串已 NUL 结尾，value 和 size 是配套 DWORD 输出。
        unsafe {
            RegGetValueW(
                root,
                path.as_ptr(),
                name.as_ptr(),
                flags,
                std::ptr::null_mut(),
                std::ptr::from_mut(value).cast(),
                size,
            )
        }
    })
}

#[cfg(windows)]
fn system_theme_with(
    read: impl FnOnce(
        windows_sys::Win32::System::Registry::HKEY,
        &[u16],
        &[u16],
        u32,
        &mut u32,
        &mut u32,
    ) -> u32,
) -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let path: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let name: Vec<u16> = "AppsUseLightTheme"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut value = 1u32;
    let mut size = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(u32::MAX);
    let status = read(
        HKEY_CURRENT_USER,
        &path,
        &name,
        RRF_RT_REG_DWORD,
        &mut value,
        &mut size,
    );
    let dark = theme_is_dark(status, value);
    tracing::debug!(
        component = "system_theme",
        event = "theme_registry_read",
        root = "HKCU",
        subkey = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        value_name = "AppsUseLightTheme",
        view = "default",
        value_type = "DWORD",
        status,
        value = if status == 0 { Some(value) } else { None },
        effective_dark = dark,
        "读取系统主题设置"
    );
    dark
}

/// 主题判定（纯函数）：注册表读取成功且 AppsUseLightTheme 为 0 时为深色。
fn theme_is_dark(status: u32, value: u32) -> bool {
    status == 0 && value == 0
}

#[cfg(not(windows))]
fn system_theme_is_dark() -> bool {
    false
}

/// 将 worker 窗口主题同步到当前用户系统主题，供服务接线使用。
pub fn apply_system_theme(window: &ResultWindow) {
    SnapTheme::get(window).invoke_apply_dark(system_theme_is_dark());
}

/// 将 worker 进度窗主题同步到当前用户系统主题，供服务接线使用。
pub fn apply_progress_theme(window: &ProgressWindow) {
    SnapTheme::get(window).invoke_apply_dark(system_theme_is_dark());
}

/// 将 worker 设置窗主题同步到当前用户系统主题，供服务接线使用。
pub fn apply_settings_theme(window: &SettingsWindow) {
    SnapTheme::get(window).invoke_apply_dark(system_theme_is_dark());
}

/// 将更新提示窗主题同步到当前用户系统主题，供服务接线使用。
pub(crate) fn apply_update_prompt_theme(window: &UpdatePromptWindow) {
    SnapTheme::get(window).invoke_apply_dark(system_theme_is_dark());
}

/// P-17：非激活显示更新提示窗，不打开主窗口或接管用户焦点。
pub(crate) fn show_update_prompt(window: &UpdatePromptWindow) -> Result<(), String> {
    window.show().map_err(|error| error.to_string())?;
    let handle = window.window().window_handle();
    if let Ok(handle) = handle.window_handle() {
        if let RawWindowHandle::Win32(win) = handle.as_raw() {
            ensure_prompt_visible_without_activation(
                win.hwnd.get() as windows_sys::Win32::Foundation::HWND,
            );
        }
    }
    Ok(())
}

/// 隐藏更新提示窗并释放 Slint 对窗口的内部引用。
pub(crate) fn hide_update_prompt(window: &UpdatePromptWindow) {
    let _ = window.hide();
}

/// 更新提示窗当前是否可见，用于确认显示后才写入已提醒记录。
pub(crate) fn update_prompt_visible(window: &UpdatePromptWindow) -> bool {
    window.window().is_visible()
}

fn ensure_prompt_visible_without_activation(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, ShowWindow};
    present_prompt_native(
        hwnd,
        // SAFETY: HWND 属于当前存活的更新提示窗。
        |window, command| unsafe { ShowWindow(window, command) },
        // SAFETY: 同步调整当前更新提示窗的层级。
        |window, order, x, y, width, height, flags| unsafe {
            SetWindowPos(window, order, x, y, width, height, flags)
        },
        // SAFETY: 读取当前线程最后一个 Win32 错误码，不访问指针。
        || unsafe { GetLastError() },
    );
}

fn present_prompt_native(
    hwnd: windows_sys::Win32::Foundation::HWND,
    show: impl FnOnce(windows_sys::Win32::Foundation::HWND, i32) -> i32,
    mut set_order: impl FnMut(
        windows_sys::Win32::Foundation::HWND,
        windows_sys::Win32::Foundation::HWND,
        i32,
        i32,
        i32,
        i32,
        u32,
    ) -> i32,
    last_error: impl FnOnce() -> u32,
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE,
    };
    // 只显示与提升层级，不调用 SetForegroundWindow；提升后立即解除置顶。
    let _ = show(hwnd, SW_SHOWNOACTIVATE);
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    for (order, stage) in [(HWND_TOPMOST, "raise"), (HWND_NOTOPMOST, "unpin")] {
        if set_order(hwnd, order, 0, 0, 0, 0, flags) == 0 {
            let error = last_error();
            tracing::warn!(
                component = "update_prompt",
                event = "update_prompt_raise_failed",
                stage,
                error,
                "更新提示窗口调整显示层级失败"
            );
            return;
        }
    }
    tracing::debug!(
        component = "update_prompt",
        event = "update_prompt_presented_without_activation",
        "更新提示窗口已非激活显示"
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivationStep {
    Present,
    Unpin,
}

type ActivationResult = Result<(), ActivationStep>;

fn activate_after_dpi(
    step: ActivationStep,
    restore_physical_geometry: impl FnOnce(),
    handle: impl FnOnce() -> Option<RawWindowHandle>,
    present: impl FnOnce(windows_sys::Win32::Foundation::HWND) -> ActivationResult,
) -> ActivationResult {
    if step == ActivationStep::Present {
        // 首次显示后 HWND 才知道目标显示器的 DPI；重设物理几何，避免按旧 DPI 放大。
        restore_physical_geometry();
    }
    if let Some(RawWindowHandle::Win32(win)) = handle() {
        return present(win.hwnd.get() as windows_sys::Win32::Foundation::HWND);
    }
    Err(step)
}

fn present_native_result(
    hwnd: windows_sys::Win32::Foundation::HWND,
    step: ActivationStep,
) -> ActivationResult {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetForegroundWindow, SetWindowPos, ShowWindow,
    };
    present_result(
        hwnd,
        step,
        // SAFETY: HWND 属于当前存活的结果窗。
        |window, command| unsafe { ShowWindow(window, command) },
        // SAFETY: 同一结果窗在本次同步展示操作期间存活。
        |window| unsafe { SetForegroundWindow(window) },
        // SAFETY: 同步调整当前结果窗的层级。
        |window, order, x, y, width, height, flags| unsafe {
            SetWindowPos(window, order, x, y, width, height, flags)
        },
        // SAFETY: 读取当前线程最后一个 Win32 错误码，不访问指针。
        || unsafe { GetLastError() },
    )
}

fn present_result(
    window: windows_sys::Win32::Foundation::HWND,
    step: ActivationStep,
    show: impl FnOnce(windows_sys::Win32::Foundation::HWND, i32) -> i32,
    activate: impl FnOnce(windows_sys::Win32::Foundation::HWND) -> i32,
    mut set_order: impl FnMut(
        windows_sys::Win32::Foundation::HWND,
        windows_sys::Win32::Foundation::HWND,
        i32,
        i32,
        i32,
        i32,
        u32,
    ) -> i32,
    last_error: impl FnOnce() -> u32,
) -> ActivationResult {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOW,
    };
    let activated = if step == ActivationStep::Present {
        // ShowWindow 的返回值是原先的可见状态；0 不表示本次显示失败。
        let _ = show(window, SW_SHOW);
        activate(window) != 0
    } else {
        false
    };
    if activated {
        tracing::debug!(
            component = "ocr_result_window",
            event = "ocr_result_activation_completed",
            "截图结果窗已切换到前台"
        );
    }

    // O-21：切到其他应用后系统可能拒绝激活。只提升显示层级，立即解除置顶，
    // 不模拟按键、不接管其他线程的输入，也不在用户再次切走后重复前置。
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    for (order, stage) in zorder_stages(activated || step == ActivationStep::Unpin) {
        if set_order(window, order, 0, 0, 0, 0, flags) == 0 {
            let error = last_error();
            tracing::warn!(
                component = "ocr_result_window",
                event = "ocr_result_raise_failed",
                stage,
                error,
                "截图结果窗调整显示层级失败"
            );
            // 已前置的窗口只重试解除置顶，避免用户切走后再次抢前台。
            return Err(if order == HWND_NOTOPMOST {
                ActivationStep::Unpin
            } else {
                ActivationStep::Present
            });
        }
    }
    if step == ActivationStep::Present && !activated {
        tracing::debug!(
            component = "ocr_result_window",
            event = "ocr_result_raised_without_focus",
            "系统拒绝激活，截图结果窗已前置并解除置顶"
        );
    }
    Ok(())
}

/// 层级调整次序（纯函数）：激活成功时只需解除可能残留的置顶；
/// 未激活时先置顶露出、再解除置顶避免永久压住其他窗口。
fn zorder_stages(activated: bool) -> Vec<(windows_sys::Win32::Foundation::HWND, &'static str)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{HWND_NOTOPMOST, HWND_TOPMOST};
    if activated {
        vec![(HWND_NOTOPMOST, "unpin")]
    } else {
        vec![(HWND_TOPMOST, "raise"), (HWND_NOTOPMOST, "unpin")]
    }
}

fn activate_or_retry(
    attempt: u8,
    visible: bool,
    activate: impl FnOnce() -> ActivationResult,
    retry: impl FnOnce(u8, ActivationStep),
    fallback: impl FnOnce(&'static str),
) {
    if !visible {
        return;
    }
    let Err(step) = activate() else {
        return;
    };
    let stage = match step {
        ActivationStep::Present => "foreground",
        ActivationStep::Unpin => "unpin",
    };
    if attempt < 2 {
        tracing::warn!(
            component = "ocr_result_window",
            event = "ocr_result_activation_retried",
            stage,
            attempt = u32::from(attempt) + 1,
            "截图结果窗展示尚未完成，继续既有重试"
        );
        retry(attempt + 1, step);
    } else {
        tracing::warn!(
            component = "ocr_result_window",
            event = "ocr_result_activation_fallback",
            stage,
            attempt = u32::from(attempt) + 1,
            fallback = "taskbar",
            "截图结果窗前台切换重试结束，提示从任务栏切换"
        );
        fallback("结果窗已显示，请从任务栏切换到截图 OCR 结果");
    }
}

fn schedule_activation<P: ResultPlatform>(
    window: &ResultWindow,
    platform: &P,
    position: slint::PhysicalPosition,
    size: slint::PhysicalSize,
    attempt: u8,
    step: ActivationStep,
) {
    let delay = if attempt == 0 { 1 } else { 16 };
    let weak = window.as_weak();
    let next = platform.clone();
    platform.after_delay(std::time::Duration::from_millis(delay), move || {
        if let Some(window) = weak.upgrade() {
            activate_or_retry(
                attempt,
                next.is_visible(&window),
                || {
                    activate_after_dpi(
                        step,
                        || next.place(&window, position, size),
                        || next.native_handle(&window),
                        |hwnd| next.present_native(hwnd, step),
                    )
                },
                |attempt, step| schedule_activation(&window, &next, position, size, attempt, step),
                |hint| {
                    // 延迟的前台兜底提示不能盖掉用户复制时遇到的错误。
                    if !window.get_hint_error() {
                        set_result_hint(&window, false, hint);
                    }
                },
            );
        }
    });
}

// Preserve TextSnap's f32 rounding and truncation (including large work areas).
// [quality-baseline approved 2026-10-03] 冻结行为换算豁免，经用户裁定保留
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn scaled_extent(extent: i32) -> i32 {
    ((extent as f32 * 0.8) as i32).clamp(1, extent.max(1))
}

/// 结果窗几何（纯函数）：工作区非正显式拒绝（S9-12），尺寸取 80% 并居中。
fn result_window_geometry(
    monitor_work_area: (i32, i32, i32, i32),
) -> Result<(slint::PhysicalPosition, slint::PhysicalSize), ResultWindowError> {
    let (wx, wy, ww, wh) = monitor_work_area;
    if ww <= 0 || wh <= 0 {
        return Err(ResultWindowError::CreateFailed(
            "显示器工作区尺寸无效".into(),
        ));
    }
    let width = scaled_extent(ww);
    let height = scaled_extent(wh);
    // scaled_extent 已保证两边为正。
    let size = slint::PhysicalSize::new(width.cast_unsigned(), height.cast_unsigned());
    let position = slint::PhysicalPosition::new(wx + (ww - width) / 2, wy + (wh - height) / 2);
    Ok((position, size))
}

fn copy_result(
    text: &str,
    copy: impl FnOnce(&str) -> Result<(), String>,
    dismiss: impl FnOnce(),
    display_error: impl FnOnce(String),
) {
    match copy(text) {
        Ok(()) => dismiss(),
        Err(reason) => display_error(format!("复制失败：{reason}")),
    }
}

trait ResultPlatform: Clone + 'static {
    fn is_dark(&self) -> bool;
    fn place(
        &self,
        window: &ResultWindow,
        position: slint::PhysicalPosition,
        size: slint::PhysicalSize,
    );
    fn show(&self, window: &ResultWindow) -> Result<(), String>;
    fn hide(&self, window: &ResultWindow);
    fn is_visible(&self, window: &ResultWindow) -> bool;
    fn native_handle(&self, window: &ResultWindow) -> Option<RawWindowHandle>;
    fn present_native(
        &self,
        hwnd: windows_sys::Win32::Foundation::HWND,
        step: ActivationStep,
    ) -> ActivationResult;
    fn after_delay(&self, delay: std::time::Duration, callback: impl FnOnce() + 'static);

    #[cfg(feature = "perf-tracing")]
    fn observe_rendering(
        &self,
        window: &ResultWindow,
        observer: impl Fn(slint::RenderingState) + 'static,
    ) -> bool;
}

#[derive(Clone, Copy)]
struct Desktop {
    read_theme: fn() -> bool,
}

const DESKTOP: Desktop = Desktop {
    read_theme: system_theme_is_dark,
};

impl ResultPlatform for Desktop {
    fn is_dark(&self) -> bool {
        (self.read_theme)()
    }
    fn place(
        &self,
        window: &ResultWindow,
        position: slint::PhysicalPosition,
        size: slint::PhysicalSize,
    ) {
        window.window().set_size(size);
        window.window().set_position(position);
    }
    fn show(&self, window: &ResultWindow) -> Result<(), String> {
        window.show().map_err(|e| e.to_string())
    }
    fn hide(&self, window: &ResultWindow) {
        let _ = window.hide();
    }
    fn is_visible(&self, window: &ResultWindow) -> bool {
        window.window().is_visible()
    }
    fn native_handle(&self, window: &ResultWindow) -> Option<RawWindowHandle> {
        let handle = window.window().window_handle();
        handle.window_handle().ok().map(|handle| handle.as_raw())
    }
    fn present_native(
        &self,
        hwnd: windows_sys::Win32::Foundation::HWND,
        step: ActivationStep,
    ) -> ActivationResult {
        present_native_result(hwnd, step)
    }
    fn after_delay(&self, delay: std::time::Duration, callback: impl FnOnce() + 'static) {
        slint::Timer::single_shot(delay, callback);
    }
    #[cfg(feature = "perf-tracing")]
    fn observe_rendering(
        &self,
        window: &ResultWindow,
        observer: impl Fn(slint::RenderingState) + 'static,
    ) -> bool {
        window
            .window()
            .set_rendering_notifier(move |state, _| observer(state))
            .is_ok()
    }
}

fn set_result_hint(window: &ResultWindow, error: bool, hint: &str) {
    window.set_hint_error(error);
    window.set_hint(hint.into());
}

fn dismiss_result(window: &ResultWindow, platform: &impl ResultPlatform) {
    window.set_ocr_text("".into());
    platform.hide(window);
}

fn show_result_with<P: ResultPlatform>(
    text: &str,
    monitor_work_area: (i32, i32, i32, i32),
    platform: &P,
    on_copy_all: impl Fn(&str) -> Result<(), String> + 'static,
) -> Result<ResultWindowHandle, ResultWindowError> {
    #[cfg(feature = "perf-tracing")]
    let task_span = tracing::Span::current();
    jchtools_foundation::perf_span!("screenshot_result_window");
    let (position, size) = result_window_geometry(monitor_work_area)?;
    let window = ResultWindow::new().map_err(|e| ResultWindowError::CreateFailed(e.to_string()))?;
    SnapTheme::get(&window).invoke_apply_dark(platform.is_dark());
    window.set_ocr_text(text.into());
    platform.place(&window, position, size);

    let weak = window.as_weak();
    let copy_platform = platform.clone();
    window.on_copy_all(move || {
        if let Some(window) = weak.upgrade() {
            let full = window.get_ocr_text();
            copy_result(
                full.as_str(),
                &on_copy_all,
                || dismiss_result(&window, &copy_platform),
                // S9-02 / U-06：复制失败按错误提示展示。
                |hint| set_result_hint(&window, true, &hint),
            );
        }
    });
    let weak = window.as_weak();
    let close_platform = platform.clone();
    let close = move || {
        if let Some(window) = weak.upgrade() {
            dismiss_result(&window, &close_platform);
        }
    };
    window.on_close_requested(close.clone());
    window.window().on_close_requested(move || {
        close();
        slint::CloseRequestResponse::KeepWindowShown
    });

    #[cfg(feature = "perf-tracing")]
    let (presentation, render_observer_supported) = {
        let presentation = Arc::new(std::sync::Mutex::new(ResultFramePerf {
            frame: Some(tracing::info_span!(
                target: "perf", parent: &task_span, "screenshot_result_first_frame"
            )),
            task: Some(task_span),
        }));
        let observer = Arc::clone(&presentation);
        let supported = platform.observe_rendering(&window, move |state| {
            if matches!(state, slint::RenderingState::AfterRendering) {
                observer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .finish("success", "first_after_rendering");
            }
        });
        (presentation, supported)
    };

    platform
        .show(&window)
        .map_err(ResultWindowError::CreateFailed)?;
    #[cfg(feature = "perf-tracing")]
    if !render_observer_supported {
        // 软件后端可能不支持首帧通知；show 返回并不代表已绘制。
        presentation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finish("unobserved", "show_returned");
    }
    // winit 首次事件循环迭代后才保证 HWND 可用。
    schedule_activation(
        &window,
        platform,
        position,
        size,
        0,
        ActivationStep::Present,
    );
    Ok(ResultWindowHandle { inner: window })
}

impl ResultWindowHandle {
    /// 创建并显示结果窗。
    ///
    /// `monitor_work_area` 为截图显示器的物理像素工作区
    /// (x, y, width, height)；初始尺寸取其 80%（O-21）。
    ///
    /// `on_copy_all` 在用户点击「复制全部」时收到全文：由调用方写剪贴板，
    /// 返回 Ok(()) 后窗口关闭（O-22：复制全部后关窗）。
    ///
    /// # Errors
    /// 窗口创建失败。
    pub fn show_for_monitor<F>(
        text: &str,
        monitor_work_area: (i32, i32, i32, i32),
        on_copy_all: F,
    ) -> Result<Self, ResultWindowError>
    where
        F: Fn(&str) -> Result<(), String> + 'static,
    {
        show_result_with(text, monitor_work_area, &DESKTOP, on_copy_all)
    }

    #[cfg(test)]
    pub(crate) fn in_memory(text: &str, area: (i32, i32, i32, i32)) -> Result<Self, String> {
        crate::init_model_platform();
        show_result_with(
            text,
            area,
            &Desktop {
                read_theme: || false,
            },
            |_| panic!("结果替换不能主动复制正文"),
        )
        .map_err(|error| error.to_string())
    }

    /// Slint 事件循环的单次驱动入口由服务消息循环集成（服务侧轮询），
    /// 此处仅暴露组件弱引用供事件循环注册。
    #[must_use]
    pub fn as_weak(&self) -> slint::Weak<ResultWindow> {
        self.inner.as_weak()
    }

    /// 窗口是否仍可见。
    #[must_use]
    pub fn is_visible(&self) -> bool {
        DESKTOP.is_visible(&self.inner)
    }

    /// 刷新当前结果窗的系统主题；服务定时调用以覆盖运行期间的主题切换。
    pub fn refresh_theme(&self) {
        apply_system_theme(&self.inner);
    }

    /// 主动关闭并清空（新截图前隐藏旧结果，O-20）。
    pub fn hide_and_clear(&self) {
        dismiss_result(&self.inner, &DESKTOP);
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
#[path = "service/protocol/test_events.rs"]
mod test_events;

#[cfg(test)]
mod presentation_tests {
    #![allow(clippy::unwrap_used)]
    use super::{
        activate_or_retry, copy_result, present_result, ActivationResult, ActivationStep,
        ResultWindowError,
    };
    use std::cell::{Cell, RefCell};
    use windows_sys::Win32::UI::WindowsAndMessaging::{HWND_NOTOPMOST, HWND_TOPMOST};

    #[test]
    fn result_activation_restores_physical_geometry_even_when_handle_is_not_ready() {
        use super::activate_after_dpi;
        use raw_window_handle::{RawWindowHandle, Win32WindowHandle};
        use std::num::NonZeroIsize;

        let size = Cell::new((1200, 720));
        assert_eq!(
            activate_after_dpi(
                ActivationStep::Present,
                || size.set((800, 480)),
                || None,
                |_| panic!("窗口句柄尚未就绪")
            ),
            Err(ActivationStep::Present)
        );
        assert_eq!(size.get(), (800, 480));
        let ready = Cell::new(false);
        assert_eq!(
            activate_after_dpi(
                ActivationStep::Present,
                || ready.set(true),
                || Some(RawWindowHandle::Win32(Win32WindowHandle::new(
                    NonZeroIsize::new(42).unwrap()
                ))),
                |hwnd| {
                    assert!(ready.get(), "须用目标显示器 DPI 恢复尺寸后再前置");
                    assert_eq!(hwnd as usize, 42);
                    Ok(())
                },
            ),
            Ok(())
        );
    }

    #[test]
    fn registry_query_requires_a_readable_light_mode_dword() {
        use super::system_theme_with;
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

        for (status, value, dark) in [
            (0, 0, true),
            (0, 1, false),
            (0, 9, false),
            (2, 0, false),
            (5, 0, false),
        ] {
            assert_eq!(
                system_theme_with(|root, path, name, flags, out, size| {
                    assert_eq!(root, HKEY_CURRENT_USER);
                    assert_eq!(flags, RRF_RT_REG_DWORD);
                    assert_eq!(*size, 4);
                    let decode = |s: &[u16]| {
                        assert_eq!(s.last(), Some(&0));
                        String::from_utf16(&s[..s.len() - 1]).unwrap()
                    };
                    assert!(decode(path).ends_with(r"Themes\Personalize"));
                    assert_eq!(decode(name), "AppsUseLightTheme");
                    *out = value;
                    status
                }),
                dark
            );
        }
    }

    use super::{show_result_with, ResultPlatform, ResultWindow};
    use slint::{PhysicalPosition, PhysicalSize};
    use std::rc::Rc;

    #[cfg(feature = "perf-tracing")]
    type FrameObserver = Box<dyn Fn(slint::RenderingState)>;

    #[derive(Default)]
    struct SurfaceState {
        visible: Cell<bool>,
        place: Cell<Option<(PhysicalPosition, PhysicalSize)>>,
        native: Option<NativeFixture>,
        fail: bool,
        #[cfg(feature = "perf-tracing")]
        accepts_frames: bool,
        #[cfg(feature = "perf-tracing")]
        observer: RefCell<Option<FrameObserver>>,
    }

    type Activation = Box<dyn FnOnce()>;

    #[derive(Clone)]
    struct Surface {
        state: Rc<SurfaceState>,
        schedule: std::sync::mpsc::Sender<Activation>,
    }

    impl Surface {
        fn new(state: SurfaceState) -> (Self, std::sync::mpsc::Receiver<Activation>) {
            let (schedule, pending) = std::sync::mpsc::channel();
            (
                Self {
                    state: Rc::new(state),
                    schedule,
                },
                pending,
            )
        }
    }

    impl ResultPlatform for Surface {
        fn is_dark(&self) -> bool {
            false
        }
        fn place(&self, _: &ResultWindow, position: PhysicalPosition, size: PhysicalSize) {
            self.state.place.set(Some((position, size)));
        }
        fn show(&self, _: &ResultWindow) -> Result<(), String> {
            if self.state.fail {
                Err("显示不可用".into())
            } else {
                self.state.visible.set(true);
                Ok(())
            }
        }
        fn hide(&self, window: &ResultWindow) {
            assert!(window.get_ocr_text().is_empty(), "隐藏前必须清除识别正文");
            self.state.visible.set(false);
        }
        fn is_visible(&self, _: &ResultWindow) -> bool {
            self.state.visible.get()
        }
        fn native_handle(&self, _: &ResultWindow) -> Option<raw_window_handle::RawWindowHandle> {
            self.state.native.as_ref().map(|_| {
                raw_window_handle::RawWindowHandle::Win32(
                    raw_window_handle::Win32WindowHandle::new(
                        std::num::NonZeroIsize::new(42).unwrap(),
                    ),
                )
            })
        }
        fn present_native(
            &self,
            hwnd: windows_sys::Win32::Foundation::HWND,
            step: ActivationStep,
        ) -> ActivationResult {
            assert_eq!(hwnd as usize, 42);
            self.state.native.as_ref().unwrap().run(hwnd, step)
        }
        fn after_delay(&self, _: std::time::Duration, callback: impl FnOnce() + 'static) {
            self.schedule.send(Box::new(callback)).unwrap();
        }
        #[cfg(feature = "perf-tracing")]
        fn observe_rendering(
            &self,
            _: &ResultWindow,
            observer: impl Fn(slint::RenderingState) + 'static,
        ) -> bool {
            if self.state.accepts_frames {
                self.state.observer.replace(Some(Box::new(observer)));
                true
            } else {
                false
            }
        }
    }

    #[test]
    fn result_lifecycle_preserves_exact_text_on_copy_failure_and_clears_it_on_copy_or_close() {
        crate::init_model_platform();
        let text = "年  月  日\n明细\t合计";
        let area = (-1040, 40, 1000, 600);
        let busy = Rc::new(Cell::new(true));
        let clipboard = Rc::new(RefCell::new(String::new()));
        let (platform, pending) = Surface::new(SurfaceState::default());
        let handle = show_result_with(text, area, &platform, {
            let busy = Rc::clone(&busy);
            let clipboard = Rc::clone(&clipboard);
            move |text| {
                if busy.get() {
                    return Err("剪贴板被占用".into());
                }
                clipboard.replace(text.into());
                Ok(())
            }
        })
        .unwrap();
        let expected_geometry = (
            PhysicalPosition::new(-940, 100),
            PhysicalSize::new(800, 480),
        );
        let surface = &platform.state;
        let window = handle.as_weak().upgrade().unwrap();
        assert_eq!(surface.place.get(), Some(expected_geometry));
        for _ in 0..3 {
            surface.place.set(None);
            pending.try_recv().unwrap()();
            assert_eq!(surface.place.get(), Some(expected_geometry));
        }
        assert!(pending.try_recv().is_err());
        assert!(!window.get_hint_error());
        assert!(window.get_hint().contains("任务栏"));

        window.invoke_copy_all();
        assert_eq!(window.get_ocr_text().as_str(), text);
        assert!(surface.visible.get());
        assert!(window.get_hint_error());
        assert_eq!(window.get_hint().as_str(), "复制失败：剪贴板被占用");

        busy.set(false);
        window.invoke_copy_all();
        assert_eq!(&*clipboard.borrow(), text);
        assert!(!surface.visible.get());
        assert!(window.get_ocr_text().is_empty());

        let (platform, pending) = Surface::new(SurfaceState::default());
        let handle = show_result_with(text, area, &platform, |_| panic!("手动关闭不复制")).unwrap();
        let weak = handle.as_weak();
        let window = weak.upgrade().unwrap();
        window.invoke_close_requested();
        assert!(!platform.state.visible.get());
        assert!(window.get_ocr_text().is_empty());
        platform.state.place.set(None);
        pending.try_recv().unwrap()();
        assert!(platform.state.place.get().is_none(), "关闭后不应再次激活");
        assert!(window.get_hint().is_empty());
        assert!(pending.try_recv().is_err());
        drop(window);
        drop(handle);
        assert!(weak.upgrade().is_none(), "交互回调不能保留已关闭的结果窗");
    }

    #[test]
    fn delayed_focus_fallback_does_not_hide_a_copy_failure() {
        crate::init_model_platform();
        let text = "仍可重试复制的正文";
        let (platform, pending) = Surface::new(SurfaceState::default());
        let handle = show_result_with(text, (0, 0, 1000, 600), &platform, |_| {
            Err("剪贴板被占用".into())
        })
        .unwrap();
        let window = handle.as_weak().upgrade().unwrap();

        window.invoke_copy_all();
        for _ in 0..3 {
            pending.try_recv().unwrap()();
        }
        assert_eq!(window.get_ocr_text().as_str(), text);
        assert!(window.get_hint_error());
        assert_eq!(window.get_hint().as_str(), "复制失败：剪贴板被占用");
    }

    #[test]
    fn rejected_result_display_does_not_schedule_foreground_work() {
        crate::init_model_platform();
        let (platform, pending) = Surface::new(SurfaceState {
            fail: true,
            ..SurfaceState::default()
        });
        let failed = show_result_with("不应显示的正文", (0, 0, 1000, 600), &platform, |_| Ok(()));
        assert!(
            matches!(failed, Err(ResultWindowError::CreateFailed(reason)) if reason == "显示不可用")
        );
        assert!(pending.try_recv().is_err());
    }

    #[cfg(feature = "perf-tracing")]
    #[test]
    fn result_observation_finishes_only_after_render_and_reports_one_terminal_state() {
        crate::init_model_platform();
        let text = "私密正文";
        let (_, events) = super::test_events::capture(|| {
            for (accepts_frames, renders) in [(true, true), (false, false), (true, false)] {
                let (platform, _pending) = Surface::new(SurfaceState {
                    accepts_frames,
                    ..SurfaceState::default()
                });
                let window =
                    show_result_with(text, (0, 0, 1000, 600), &platform, |_| Ok(())).unwrap();
                if accepts_frames {
                    let observer = platform.state.observer.borrow();
                    let observer = observer.as_ref().unwrap();
                    observer(slint::RenderingState::BeforeRendering);
                    if renders {
                        observer(slint::RenderingState::AfterRendering);
                        observer(slint::RenderingState::AfterRendering);
                    }
                }
                drop(window);
            }
        });
        let outcomes: Vec<_> = events
            .iter()
            .filter(|event| event.field("event") == Some("screenshot_result_presentation_done"))
            .map(|event| {
                assert_eq!(event.level(), tracing::Level::INFO);
                assert!(!event.contains(text), "性能日志不能包含识别正文");
                (event.field("result"), event.field("endpoint"))
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                (Some("success"), Some("first_after_rendering")),
                (Some("unobserved"), Some("show_returned")),
                (Some("not_rendered"), Some("window_released")),
            ]
        );
    }

    #[test]
    fn clipboard_failure_keeps_exact_text_available_to_retry() {
        let text = "列一    列二\n\t第二行";
        let displayed = Cell::new(Some(text));
        let hint = RefCell::new(String::new());
        for busy in [true, false] {
            copy_result(
                displayed.get().unwrap_or_default(),
                |copied| {
                    assert_eq!(copied, text);
                    if busy {
                        Err("剪贴板忙".into())
                    } else {
                        Ok(())
                    }
                },
                || displayed.set(None),
                |error| {
                    hint.replace(error);
                },
            );
            if busy {
                assert_eq!(displayed.get(), Some(text));
                assert_eq!(hint.borrow().as_str(), "复制失败：剪贴板忙");
            }
        }
        assert_eq!(displayed.get(), None);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum NativeAction {
        Show,
        Focus,
        Raise,
        Unpin,
    }

    struct NativeFixture {
        foreground: bool,
        positions: RefCell<std::collections::VecDeque<i32>>,
        actions: RefCell<Vec<NativeAction>>,
        error_reads: Cell<u32>,
    }

    impl NativeFixture {
        fn new(foreground: bool, positions: impl IntoIterator<Item = i32>) -> Self {
            Self {
                foreground,
                positions: RefCell::new(positions.into_iter().collect()),
                actions: RefCell::default(),
                error_reads: Cell::new(0),
            }
        }

        fn actions(&self) -> Vec<NativeAction> {
            self.actions.take()
        }

        fn run(
            &self,
            window: windows_sys::Win32::Foundation::HWND,
            step: ActivationStep,
        ) -> ActivationResult {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOW,
            };

            present_result(
                window,
                step,
                |handle, command| {
                    assert_eq!(handle, window);
                    assert_eq!(command, SW_SHOW);
                    self.actions.borrow_mut().push(NativeAction::Show);
                    0 // 窗口此前不显示，不是 ShowWindow 失败。
                },
                |handle| {
                    assert_eq!(handle, window);
                    self.actions.borrow_mut().push(NativeAction::Focus);
                    i32::from(self.foreground)
                },
                |handle, order, x, y, width, height, flags| {
                    assert_eq!(handle, window);
                    assert_eq!((x, y, width, height), (0, 0, 0, 0));
                    assert_eq!(flags, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    let action = if order == HWND_TOPMOST {
                        NativeAction::Raise
                    } else {
                        assert_eq!(order, HWND_NOTOPMOST);
                        NativeAction::Unpin
                    };
                    self.actions.borrow_mut().push(action);
                    self.positions.borrow_mut().pop_front().unwrap()
                },
                || {
                    self.error_reads.set(self.error_reads.get() + 1);
                    5
                },
            )
        }
    }

    #[test]
    fn native_activation_only_raises_if_focus_is_denied_and_preserves_the_failure_stage() {
        use NativeAction::{Focus, Raise, Show, Unpin};
        for (foreground, positions, sequence, result, error_stage) in [
            (true, &[1][..], &[Show, Focus, Unpin][..], Ok(()), None),
            (false, &[1, 1], &[Show, Focus, Raise, Unpin], Ok(()), None),
            (
                false,
                &[0],
                &[Show, Focus, Raise],
                Err(ActivationStep::Present),
                Some("raise"),
            ),
            (
                false,
                &[1, 0],
                &[Show, Focus, Raise, Unpin],
                Err(ActivationStep::Unpin),
                Some("unpin"),
            ),
        ] {
            let native = NativeFixture::new(foreground, positions.iter().copied());
            let (outcome, events) = super::test_events::capture(|| {
                native.run(std::ptr::dangling_mut(), ActivationStep::Present)
            });
            assert_eq!(native.actions().as_slice(), sequence);
            assert_eq!(outcome, result);
            assert_eq!(native.error_reads.get(), u32::from(error_stage.is_some()));
            let error = events
                .iter()
                .find(|event| event.level() == tracing::Level::WARN);
            assert_eq!(error.and_then(|event| event.field("stage")), error_stage);
            assert_eq!(
                error.and_then(|event| event.field("error")),
                error_stage.map(|_| "5")
            );
        }
    }

    #[test]
    fn unpin_retry_does_not_move_show_raise_or_focus_the_result_again() {
        use NativeAction::{Focus, Raise, Show, Unpin};

        crate::init_model_platform();
        let (platform, pending) = Surface::new(SurfaceState {
            native: Some(NativeFixture::new(false, [1, 0, 1])),
            ..SurfaceState::default()
        });
        let handle = show_result_with("保留窗口位置", (0, 0, 1000, 600), &platform, |_| {
            Ok(())
        })
        .unwrap();
        let window = handle.as_weak().upgrade().unwrap();
        let native = platform.state.native.as_ref().unwrap();
        pending.try_recv().unwrap()();
        assert_eq!(native.actions(), [Show, Focus, Raise, Unpin]);

        let moved = (PhysicalPosition::new(300, 240), PhysicalSize::new(840, 520));
        platform.state.place.set(Some(moved));
        pending.try_recv().unwrap()();
        assert_eq!(native.actions(), [Unpin]);
        assert_eq!(platform.state.place.get(), Some(moved));
        assert_eq!(window.get_ocr_text().as_str(), "保留窗口位置");
        assert!(window.get_hint().is_empty());
        assert!(pending.try_recv().is_err());
    }

    #[test]
    fn activation_retries_only_visible_windows_and_falls_back_after_third_failure() {
        let attempt = Cell::new(0);
        let fallback = Cell::new("");
        let (_, events) = super::test_events::capture(|| {
            for expected in [1, 2, 2] {
                activate_or_retry(
                    attempt.get(),
                    true,
                    || Err(ActivationStep::Present),
                    |n, step| {
                        assert_eq!(step, ActivationStep::Present);
                        attempt.set(n);
                    },
                    |hint| fallback.set(hint),
                );
                assert_eq!(attempt.get(), expected);
            }
        });
        let failures: Vec<_> = events
            .iter()
            .filter_map(|event| {
                let attempt = event.field("attempt")?;
                assert_eq!(event.level(), tracing::Level::WARN);
                assert!(!event.contains("success"));
                Some((event.field("event")?, attempt))
            })
            .collect();
        assert_eq!(
            failures,
            [
                ("ocr_result_activation_retried", "1"),
                ("ocr_result_activation_retried", "2"),
                ("ocr_result_activation_fallback", "3"),
            ]
        );
        assert!(fallback.get().contains("任务栏"));
        for visible in [false, true] {
            activate_or_retry(
                0,
                visible,
                || {
                    assert!(visible, "已关闭的窗口不能抢焦点");
                    Ok(())
                },
                |_, _| panic!("不应继续重试"),
                |_| panic!("不应显示任务栏提示"),
            );
        }
    }
}
