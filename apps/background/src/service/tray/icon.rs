//! 内嵌品牌托盘图标：对齐的 PNG 资源加载为 HICON，并按托盘线程缓存复用。

use std::cell::OnceCell;
use std::ptr::null_mut;

use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, GetSystemMetrics, HICON, SM_CXSMICON, SM_CYSMICON,
};

// CreateIconFromResourceEx 要求资源起点按 DWORD 对齐；图像直接编入 worker，不依赖外部文件。
#[repr(align(4))]
struct IconPng([u8; include_bytes!("../../../../../resources/app-icon.png").len()]);
static ICON_PNG: IconPng = IconPng(*include_bytes!("../../../../../resources/app-icon.png"));

type CreateIcon = unsafe extern "system" fn(*const u8, u32, i32, u32, i32, i32, u32) -> HICON;
type ReleaseIcon = unsafe extern "system" fn(HICON) -> i32;

struct IconApi {
    metric: unsafe extern "system" fn(i32) -> i32,
    create: CreateIcon,
    release: ReleaseIcon,
}

const SYSTEM_ICON: IconApi = IconApi {
    metric: GetSystemMetrics,
    create: CreateIconFromResourceEx,
    release: DestroyIcon,
};

struct TrayIcon(HICON, ReleaseIcon);
impl Drop for TrayIcon {
    fn drop(&mut self) {
        // SAFETY: 此句柄仅由 CreateIconFromResourceEx 创建，归当前托盘线程独占。
        if unsafe { (self.1)(self.0) } == 0 {
            tracing::warn!(event = "ocr_tray_icon_release_failed", error = %std::io::Error::last_os_error(), "释放托盘品牌图标失败");
        }
    }
}

fn load_notification_icon(api: &IconApi) -> Option<TrayIcon> {
    let size = u32::try_from(ICON_PNG.0.len()).ok()?;
    // SAFETY: 只读取 Windows 通知区使用的小图标尺寸，不修改 DPI 或系统设置。
    let width = unsafe { (api.metric)(SM_CXSMICON) };
    // SAFETY: 同上，仅查询系统度量。
    let height = unsafe { (api.metric)(SM_CYSMICON) };
    // SAFETY: 对齐的内置 PNG 在进程存续期间有效，API 仅读取资源字节；
    // 0x30000 为 Win32 图标资源格式，flags=0 使返回句柄由本线程负责释放。
    let icon = unsafe { (api.create)(ICON_PNG.0.as_ptr(), size, 1, 0x0003_0000, width, height, 0) };
    if icon.is_null() {
        tracing::error!(event = "ocr_tray_icon_load_failed", error = %std::io::Error::last_os_error(), "内置秒启工具箱托盘图标加载失败");
        None
    } else {
        Some(TrayIcon(icon, api.release))
    }
}

thread_local! {
    static NOTIFICATION_ICON: OnceCell<Option<TrayIcon>> = const { OnceCell::new() };
}

/// 图标按托盘线程缓存一次，复用注册、通知和 Explorer 重建；线程结束时释放句柄。
pub(super) fn notification_icon() -> HICON {
    NOTIFICATION_ICON.with(|cache| icon_for(cache, &SYSTEM_ICON))
}

fn icon_for(cache: &OnceCell<Option<TrayIcon>>, api: &IconApi) -> HICON {
    cache
        .get_or_init(|| load_notification_icon(api))
        .as_ref()
        .map_or(null_mut(), |icon| icon.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static ICON_DISABLED: Cell<bool> = const { Cell::new(false) };
        static ICON_LIVE: Cell<bool> = const { Cell::new(false) };
        static LOADS: Cell<usize> = const { Cell::new(0) };
    }

    unsafe extern "system" fn small_icon_metric(index: i32) -> i32 {
        if index == SM_CXSMICON {
            20
        } else {
            24
        }
    }

    unsafe extern "system" fn load_icon(
        resource: *const u8,
        size: u32,
        _: i32,
        _: u32,
        width: i32,
        height: i32,
        _: u32,
    ) -> HICON {
        LOADS.with(|loads| loads.set(loads.get() + 1));
        if ICON_DISABLED.with(Cell::get)
            || (width, height) != (20, 24)
            || resource.align_offset(4) != 0
        {
            return null_mut();
        }
        // SAFETY: 调用者提供编译期嵌入、长度为 size 的静态 PNG；只读。
        let png = unsafe { std::slice::from_raw_parts(resource, size as usize) };
        let Ok(image) = image::load_from_memory_with_format(png, image::ImageFormat::Png) else {
            return null_mut();
        };
        if image.width() == 0 || image.height() == 0 || ICON_LIVE.with(|live| live.replace(true)) {
            return null_mut();
        }
        std::ptr::dangling_mut()
    }

    unsafe extern "system" fn release_icon(_: HICON) -> i32 {
        ICON_LIVE.with(|live| i32::from(live.replace(false)))
    }

    const ICON: IconApi = IconApi {
        metric: small_icon_metric,
        create: load_icon,
        release: release_icon,
    };

    #[test]
    fn valid_brand_resource_is_reused_and_released_when_the_owner_exits() {
        let cache = OnceCell::new();
        let icon = icon_for(&cache, &ICON);
        assert!(!icon.is_null());
        assert_eq!(icon_for(&cache, &ICON), icon);
        LOADS.with(|loads| assert_eq!(loads.get(), 1));
        drop(cache);
        ICON_LIVE.with(|live| assert!(!live.get()));
    }

    #[test]
    fn failed_decode_leaves_no_handle_and_does_not_redecode_for_each_notification() {
        let cache = OnceCell::new();
        ICON_DISABLED.with(|disabled| disabled.set(true));
        assert!(icon_for(&cache, &ICON).is_null());
        ICON_DISABLED.with(|disabled| disabled.set(false));
        assert!(icon_for(&cache, &ICON).is_null());
        LOADS.with(|loads| assert_eq!(loads.get(), 1));
        ICON_LIVE.with(|live| assert!(!live.get()));
    }
}
