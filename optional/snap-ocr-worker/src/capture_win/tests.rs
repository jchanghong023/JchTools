//! `capture_win` 内联测试模块原样搬移。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{
    capture_pixels_are_unusable, capture_with, error, gdi_replaced_ok, image_belongs_to_main,
    interpret_message_result, wide, CaptureGdi,
};
use std::cell::RefCell;
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{BITMAPINFO, HBITMAP, HDC, HGDIOBJ, MONITORINFO};

#[path = "../service/protocol/test_events.rs"]
mod test_events;

// 覆盖 O-17/O-29：尺寸乘积溢出不能使无效缓冲通过校验或令截图线程 panic。
#[test]
fn bgr_dimensions_reject_overflow_without_allocating() {
    assert!(super::BgrImage::from_vec(usize::MAX, 2, Vec::new()).is_err());
    assert!(super::BgrImage::from_vec(usize::MAX / 3 + 1, 1, Vec::new()).is_err());
    assert!(super::BgrImage::from_vec(1usize << (usize::BITS - 1), 2, Vec::new()).is_err());
    assert!(super::BgrImage::from_vec(2, 1, vec![0; 5]).is_err());
    assert!(super::BgrImage::from_vec(2, 1, vec![0; 6]).is_ok());
}

// 覆盖 O-17/O-18 回归：全黑是合法截图内容，不能仅凭像素全零拒绝捕获。
#[test]
fn all_black_frame_is_not_marked_unusable() {
    assert!(!capture_pixels_are_unusable(&[0; 4 * 16 * 16]));
}

// 覆盖 O-18/O-30 回归：GetMessageW 的 -1 是截图链路故障，不能伪装成取消。
#[test]
fn failed_message_loop_is_reported_as_error() {
    assert!(interpret_message_result(-1).is_err());
    assert!(!interpret_message_result(0).unwrap());
    assert!(interpret_message_result(1).unwrap());
}

// 覆盖 S9-10：SelectObject 摘下旧对象的失败形态有空句柄与 HGDI_ERROR(-1)
// 两种，只判 is_null 会漏掉 -1——遮罩路径此前与主路径口径不一致。
#[test]
fn gdi_selection_rejects_null_and_hgdi_error() {
    assert!(gdi_replaced_ok(0x1234_usize as *mut std::ffi::c_void));
    assert!(!gdi_replaced_ok(std::ptr::null_mut::<std::ffi::c_void>()));
    assert!(
        !gdi_replaced_ok((-1_isize) as *mut std::ffi::c_void),
        "HGDI_ERROR(-1) 必须判为失败（S9-10）"
    );
}

// 覆盖 S9-11：隐藏候选窗口按完整进程路径比对——basename 撞名的另装
// 实例不隐藏；大小写与 \\?\ 前缀差异不影响判定；未登记主程序时一律
// 不按名字隐藏。
#[test]
fn main_window_hidden_only_by_full_registered_path() {
    let main = r"C:\Program Files\JchTools\JchTools.exe";
    // 大小写不敏感。
    assert!(image_belongs_to_main(
        r"c:\program files\jchtools\JchTools.exe",
        Some(main)
    ));
    // \\?\ 前缀差异不影响。
    assert!(image_belongs_to_main(
        r"\\?\C:\Program Files\JchTools\JchTools.exe",
        Some(main)
    ));
    assert!(
        !image_belongs_to_main(r"D:\tools\JchTools\JchTools.exe", Some(main)),
        "另装实例（basename 相同、完整路径不同）不得隐藏（S9-11）"
    );
    assert!(
        !image_belongs_to_main(r"C:\Program Files\JchTools\JchTools.exe", None),
        "未登记主程序路径时不按名字隐藏"
    );
    assert!(!image_belongs_to_main(
        r"C:\Windows\System32\cmd.exe",
        Some(main)
    ));
}

// 覆盖 O-18/O-29：左键松开已写入矩形，但更早投递的取消完成消息
// 随后被取出时，必须丢弃选区，不得交给 OCR。
#[test]
fn cancellation_discards_an_already_recorded_selection() {
    let rect = RECT {
        left: 10,
        top: 20,
        right: 30,
        bottom: 40,
    };
    assert!(super::completed_selection(Some(rect), false).is_none());
    assert!(super::completed_selection(Some(rect), true).is_some());
    assert!(super::completed_selection(None, true).is_none());
}

#[test]
fn bgr_image_dimensions_and_png_round_trip_swap_channels() {
    // 输入 BGR：红像素 (30,20,10)、绿像素 (60,50,40)（均为 BGR 字节序）。
    let image = super::BgrImage::from_vec(2, 1, vec![10, 20, 30, 40, 50, 60]).unwrap();
    assert_eq!(image.width(), 2);
    assert_eq!(image.height(), 1);
    assert_eq!(image.bgr_pixels(), &[10, 20, 30, 40, 50, 60]);
    let png = image.png_bytes().unwrap();
    let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .unwrap()
        .to_rgb8();
    assert_eq!(decoded.dimensions(), (2, 1));
    assert_eq!(decoded.as_raw(), &[30, 20, 10, 60, 50, 40]);
}

#[test]
fn registered_image_path_is_replaced_and_cleared_between_installations() {
    use std::path::Path;
    use std::sync::Mutex;

    let slot = Mutex::new(None);
    let is_registered = |image| image_belongs_to_main(image, slot.lock().unwrap().as_deref());
    let first = r"C:\App\JchTools.exe";
    let second = r"D:\App\JchTools.exe";
    assert!(!is_registered(first));
    super::register_image_path(&slot, Some(Path::new(first)));
    assert!(is_registered(r"\\?\c:\app\jchTOOLS.exe"));
    assert!(!is_registered(second));

    super::register_image_path(&slot, Some(Path::new(second)));
    assert!(!is_registered(first));
    assert!(is_registered(second));

    super::register_image_path(&slot, None);
    assert!(!is_registered(second));
}

#[test]
fn wide_and_error_helpers_format_nul_terminated_text() {
    assert_eq!(wide("ab"), vec![97, 98, 0]);
    assert_eq!(wide("中"), vec![0x4e2d_u16, 0]);
    assert!(error("无法定位显示器").contains("无法定位显示器"));
}

fn monitor() -> MONITORINFO {
    MONITORINFO {
        rcMonitor: RECT {
            left: -12,
            top: -4,
            right: -9,
            bottom: -2,
        },
        rcWork: RECT {
            left: -11,
            top: -4,
            right: -9,
            bottom: -3,
        },
        ..MONITORINFO::default()
    }
}

#[derive(Default)]
pub(super) struct MemoryDesktop {
    pub(super) calls: RefCell<Vec<&'static str>>,
    pub(super) fault: &'static str,
}

impl MemoryDesktop {
    fn succeeds(&self, operation: &'static str) -> bool {
        self.calls.borrow_mut().push(operation);
        operation != self.fault
    }

    fn handle(&self, operation: &'static str, token: usize) -> HGDIOBJ {
        if self.succeeds(operation) {
            token as HGDIOBJ
        } else {
            std::ptr::null_mut()
        }
    }
}

impl CaptureGdi for MemoryDesktop {
    fn screen(&self) -> HDC {
        self.handle("screen", 1)
    }
    fn memory(&self, _: HDC) -> HDC {
        self.handle("memory", 2)
    }
    fn bitmap(&self, _: HDC, _: i32, _: i32) -> HBITMAP {
        self.handle("bitmap", 3)
    }
    fn select(&self, _: HDC, object: HGDIOBJ) -> HGDIOBJ {
        if object as usize == 3 {
            if self.succeeds("select") {
                4_usize as HGDIOBJ
            } else {
                (-1_isize) as HGDIOBJ
            }
        } else {
            self.handle("restore", 3)
        }
    }
    fn copy(&self, _: HDC, _: HDC, source: RECT, size: (i32, i32)) -> bool {
        assert_eq!((source.left, source.top, size), (-12, -4, (3, 2)));
        self.succeeds("copy")
    }
    fn read(&self, _: HDC, _: HBITMAP, rows: i32, pixels: &mut [u8], info: &mut BITMAPINFO) -> i32 {
        assert_eq!(
            (
                info.bmiHeader.biWidth,
                info.bmiHeader.biHeight,
                info.bmiHeader.biBitCount
            ),
            (3, -2, 32)
        );
        assert_eq!(pixels.len(), 24);
        pixels[0..4].copy_from_slice(&[3, 8, 21, 0]);
        if self.succeeds("read") {
            rows
        } else {
            rows - 1
        }
    }
    fn delete_dc(&self, _: HDC) -> bool {
        self.succeeds("delete_dc")
    }
    fn delete_bitmap(&self, _: HBITMAP) -> bool {
        self.succeeds("delete_bitmap")
    }
    fn release_screen(&self, _: HDC) -> bool {
        self.succeeds("release_screen")
    }
}

struct Restore<'a>(&'a MemoryDesktop);

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        self.0.calls.borrow_mut().push("show");
    }
}

fn capture_desktop(
    desktop: &MemoryDesktop,
    info: MONITORINFO,
) -> Result<super::CaptureFrame, String> {
    capture_with(
        || Ok(info),
        || {
            if desktop.succeeds("hide") {
                Ok(Restore(desktop))
            } else {
                Err(error("无法隐藏程序窗口"))
            }
        },
        || if desktop.succeeds("flush") { 0 } else { -1 },
        desktop,
    )
}

#[test]
fn negative_monitor_origin_and_work_area_survive_capture() {
    let desktop = MemoryDesktop::default();
    let frame = capture_desktop(&desktop, monitor()).unwrap();
    assert_eq!(
        (frame.width, frame.height, frame.origin, frame.work),
        (3, 2, (-12, -4), (-11, -4, 2, 1))
    );
    assert_eq!(&frame.bgra[..4], &[3, 8, 21, 0]);
    assert_eq!(
        &*desktop.calls.borrow(),
        &[
            "hide",
            "flush",
            "screen",
            "memory",
            "bitmap",
            "select",
            "copy",
            "restore",
            "read",
            "delete_dc",
            "delete_bitmap",
            "release_screen",
            "show",
        ]
    );
}

#[test]
fn invalid_display_or_work_area_never_hides_windows() {
    let desktop = MemoryDesktop::default();
    for (area, reason) in [
        (
            MONITORINFO {
                rcMonitor: RECT::default(),
                ..monitor()
            },
            "显示器尺寸无效",
        ),
        (
            MONITORINFO {
                rcWork: RECT::default(),
                ..monitor()
            },
            "显示器工作区尺寸无效",
        ),
        (
            MONITORINFO {
                rcMonitor: RECT {
                    left: i32::MIN,
                    right: 1,
                    ..monitor().rcMonitor
                },
                ..monitor()
            },
            "显示器尺寸无效",
        ),
    ] {
        assert_eq!(
            capture_desktop(&desktop, area).err().as_deref(),
            Some(error(reason).as_str())
        );
    }
    assert!(desktop.calls.borrow().is_empty());
}

#[test]
fn capture_failure_releases_every_acquired_resource_before_showing_windows() {
    for (fault, reason, cleanup) in [
        ("hide", "无法隐藏程序窗口", &["hide"][..]),
        ("flush", "桌面合成刷新失败", &["flush", "show"][..]),
        ("screen", "无法读取桌面", &["screen", "show"][..]),
        (
            "memory",
            "桌面像素读取失败",
            &["memory", "release_screen", "show"][..],
        ),
        (
            "bitmap",
            "桌面像素读取失败",
            &["bitmap", "delete_dc", "release_screen", "show"][..],
        ),
        (
            "select",
            "桌面像素读取失败",
            &[
                "select",
                "delete_dc",
                "delete_bitmap",
                "release_screen",
                "show",
            ][..],
        ),
        (
            "copy",
            "桌面像素读取失败",
            &[
                "copy",
                "restore",
                "delete_dc",
                "delete_bitmap",
                "release_screen",
                "show",
            ][..],
        ),
        (
            "restore",
            "桌面像素读取失败",
            &[
                "restore",
                "delete_dc",
                "delete_bitmap",
                "release_screen",
                "show",
            ][..],
        ),
        (
            "read",
            "桌面像素读取失败",
            &[
                "read",
                "delete_dc",
                "delete_bitmap",
                "release_screen",
                "show",
            ][..],
        ),
        (
            "delete_dc",
            "截图资源清理失败",
            &["delete_dc", "delete_bitmap", "release_screen", "show"][..],
        ),
        (
            "delete_bitmap",
            "截图资源清理失败",
            &["delete_bitmap", "release_screen", "show"][..],
        ),
        (
            "release_screen",
            "截图资源清理失败",
            &["release_screen", "show"][..],
        ),
    ] {
        let desktop = MemoryDesktop {
            fault,
            ..MemoryDesktop::default()
        };
        assert_eq!(
            capture_desktop(&desktop, monitor()).err().as_deref(),
            Some(error(reason).as_str()),
            "{fault}"
        );
        assert!(desktop.calls.borrow().ends_with(cleanup), "{fault}");
    }
}

#[test]
fn dpi_failure_is_exposed_as_an_error_instead_of_a_misaligned_selection() {
    assert_eq!(
        super::enable_dpi_with(|| false).unwrap_err(),
        "截图失败：无法启用逐显示器 DPI 感知"
    );
    assert_eq!(super::enable_dpi_with(|| true), Ok(()));
}

#[test]
fn monitor_query_resolves_signed_pointer_coordinates_and_rejects_unusable_native_input() {
    use super::monitor_info_with;
    use windows_sys::Win32::{Foundation::POINT, Graphics::Gdi::HMONITOR};

    let cursor = |point: &mut POINT| {
        *point = POINT { x: -10, y: -4 };
        Ok(())
    };
    let nearest = |point: POINT| {
        assert_eq!((point.x, point.y), (-10, -4));
        1_usize as HMONITOR
    };
    let valid = monitor_info_with(cursor, nearest, |screen, info| {
        assert_eq!(screen as usize, 1);
        assert_eq!(info.cbSize as usize, std::mem::size_of::<MONITORINFO>());
        info.rcMonitor = monitor().rcMonitor;
        info.rcWork = monitor().rcWork;
        Ok(())
    })
    .unwrap();
    assert_eq!(valid.rcWork.left, -11);
    let cursor_failed = monitor_info_with(
        |_| Err(std::io::Error::from_raw_os_error(5)),
        |_| panic!("鼠标坐标不可用"),
        |_, _| panic!("未定位显示器"),
    );
    assert_eq!(
        cursor_failed.err().as_deref(),
        Some("截图失败：无法定位鼠标")
    );
    let missing = monitor_info_with(
        cursor,
        |_| std::ptr::null_mut(),
        |_, _| panic!("未定位显示器"),
    );
    assert_eq!(missing.err().as_deref(), Some("截图失败：无法定位显示器"));
    let (read_failed, events) = test_events::capture(|| {
        monitor_info_with(cursor, nearest, |_, _| {
            Err(std::io::Error::other("私有显示器描述"))
        })
    });
    assert_eq!(
        read_failed.err().as_deref(),
        Some("截图失败：无法读取显示器信息")
    );
    let diagnostic = events
        .iter()
        .find(|event| event.field("event") == Some("ocr_capture_native_failed"))
        .unwrap();
    assert_eq!(diagnostic.level(), tracing::Level::ERROR);
    assert_eq!(diagnostic.field("stage"), Some("GetMonitorInfoW"));
    assert!(!diagnostic.contains("私有显示器描述"));
}

#[test]
fn overlay_back_buffer_retires_dc_before_deleting_selected_bitmap() {
    use super::overlay::BackBuffer;
    for (fault, cleanup) in [
        ("memory", &["memory"][..]),
        ("bitmap", &["memory", "bitmap", "delete_dc"][..]),
        (
            "select",
            &["memory", "bitmap", "select", "delete_dc", "delete_bitmap"][..],
        ),
        (
            "restore",
            &[
                "memory",
                "bitmap",
                "select",
                "restore",
                "delete_dc",
                "delete_bitmap",
            ][..],
        ),
    ] {
        let desktop = MemoryDesktop {
            fault,
            ..MemoryDesktop::default()
        };
        let buffer = BackBuffer::new(&desktop, 1_usize as HDC, 24, 32);
        assert_eq!(buffer.is_some(), fault == "restore");
        drop(buffer);
        assert_eq!(&*desktop.calls.borrow(), cleanup);
    }
}

#[test]
fn png_rejects_unrepresentable_dimensions_and_empty_images() {
    let empty_png = super::BgrImage::from_vec(0, 1, vec![]).unwrap();
    assert!(empty_png.png_bytes().unwrap_err().contains("PNG 编码失败"));
    if let Ok(oversize) = usize::try_from(u64::from(u32::MAX) + 1) {
        for (w, h, reason) in [(oversize, 0, "图像宽度"), (0, oversize, "图像高度")] {
            let input = super::BgrImage::from_vec(w, h, vec![]).unwrap();
            assert!(input.png_bytes().unwrap_err().contains(reason));
        }
    }
}
