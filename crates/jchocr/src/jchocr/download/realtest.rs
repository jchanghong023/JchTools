use std::io::Cursor;

use jchtools_foundation::realtest;

use super::fetch_image_with_redirects;

#[test]
fn image() {
    const PUBLIC_PNG: &str =
        "https://raw.githubusercontent.com/slint-ui/slint/v1.19.1/logo/MadeWithSlint-logo-whitebg.png";

    realtest::run("image", |_| {
        if !cfg!(windows) {
            return Err("未验证：此项需要 Windows 系统代理和信任链");
        }
        realtest::network::observe(|| {
            realtest::log("图片：下载固定公开 PNG，不允许跳转");
            let bytes = fetch_image_with_redirects(PUBLIC_PNG.to_owned(), false)
                .map_err(|_| "固定公开图片下载失败")?;
            let mut reader =
                image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(2048);
            limits.max_image_height = Some(2048);
            limits.max_alloc = Some(32 * 1024 * 1024);
            reader.limits(limits);
            let _decoded = reader
                .decode()
                .map_err(|_| "固定图片 PNG 解码失败或超过解码上限")?;
            realtest::log("图片：PNG 解码通过；未运行 OCR");
            Ok(())
        })
    });
}
