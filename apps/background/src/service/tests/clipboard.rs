//! 剪贴板内存准备回归：CF_DIB 行对齐/底向上/BGR 转换与发布前状态复核。
//! 真实剪贴板读写（需窗口站隔离）已删除；此处只验证进程内全局内存中的 DIB。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::service::clipboard::{prepare_dib, publish_state_error};
use crate::service::CopyState;
use windows_sys::Win32::Graphics::Gdi::BITMAPINFOHEADER;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

fn image_2x2() -> crate::image_copy::CompressedImage {
    // RGB 像素（行主序，自上而下）：红、绿 / 蓝、白。
    crate::image_copy::CompressedImage {
        png: Vec::new(),
        width: 2,
        height: 2,
        rgb: vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255],
    }
}

#[test]
fn prepare_dib_writes_bottom_up_bgr_rows_with_padding() {
    let memory = prepare_dib(&image_2x2()).unwrap();
    let data = unsafe { GlobalLock(memory.0) };
    assert!(!data.is_null());
    let size = unsafe { GlobalSize(memory.0) };
    // BITMAPINFOHEADER(40) + 行步幅 8×2。
    assert_eq!(size, 40 + 16);
    let header = unsafe { &*data.cast::<BITMAPINFOHEADER>() };
    assert_eq!(header.biSize, 40);
    assert_eq!(header.biWidth, 2);
    assert_eq!(header.biHeight, 2, "正高度 = bottom-up");
    assert_eq!(header.biBitCount, 24);
    assert_eq!(header.biSizeImage, 16);
    let pixels = unsafe { std::slice::from_raw_parts(data.cast::<u8>().add(40), 16) };
    // 第一存储行 = 图像底行（蓝、白）的 BGR + 2 字节零填充。
    assert_eq!(&pixels[0..6], &[255, 0, 0, 255, 255, 255]);
    assert_eq!(&pixels[6..8], &[0, 0]);
    // 第二存储行 = 图像顶行（红、绿）的 BGR + 填充。
    assert_eq!(&pixels[8..11], &[0, 0, 255]);
    assert_eq!(&pixels[11..14], &[0, 255, 0]);
    assert_eq!(&pixels[14..16], &[0, 0]);
    unsafe { GlobalUnlock(memory.0) };
}

fn prepare_error(image: &crate::image_copy::CompressedImage) -> String {
    match prepare_dib(image) {
        Ok(_) => panic!("应失败"),
        Err(error) => error,
    }
}

#[test]
fn prepare_dib_rejects_out_of_range_dimensions() {
    let mut image = image_2x2();
    image.width = u32::MAX;
    assert!(prepare_error(&image).contains("宽度超出范围"));
    let mut image = image_2x2();
    image.height = u32::MAX;
    assert!(prepare_error(&image).contains("高度超出范围"));
    let mut image = image_2x2();
    image.width = 100_000;
    image.height = 2_000_000_000;
    assert!(prepare_error(&image).contains("大小超出范围"));
}

#[test]
fn publish_state_error_requires_active_task_and_unchanged_sequence() {
    assert!(publish_state_error(CopyState::Active, 7, 7).is_ok());
    assert_eq!(
        publish_state_error(CopyState::Cancelled, 7, 7).unwrap_err(),
        "图片复制任务已取消或失效，未复制"
    );
    assert_eq!(
        publish_state_error(CopyState::Published, 7, 7).unwrap_err(),
        "图片复制任务已取消或失效，未复制"
    );
    assert_eq!(
        publish_state_error(CopyState::Active, 8, 7).unwrap_err(),
        "剪贴板已有新内容，本次截图已失效，未复制"
    );
    // 取消优先于序列号变化。
    assert!(publish_state_error(CopyState::Cancelled, 8, 7)
        .unwrap_err()
        .contains("已取消"));
}
