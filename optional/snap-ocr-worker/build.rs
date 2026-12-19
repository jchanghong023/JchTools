#[path = "../../build_support/windows_brand.rs"]
mod windows_brand;

// 截图 OCR worker 的 Slint 编译（结果窗，O-21）。
// 字体由 Rust include_bytes! 编入服务程序；缺少源码资产即编译失败（O-05/O-09）。
fn main() {
    // 显式夹具依赖不能取代原有包内源码、Slint 及资产的构建失效范围。
    println!("cargo:rerun-if-changed=.");
    println!("cargo:rerun-if-changed=../../resources/app-icon.png");
    println!("cargo:rerun-if-changed=../../ui/theme.slint");
    println!("cargo:rerun-if-changed=../../ui/widgets.slint");
    println!("cargo:rerun-if-changed=../../ui/model.slint");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        windows_brand::embed(&repo, "snap-ocr-worker", "秒启工具箱截图后台服务");
    }
    std::thread::Builder::new()
        .name("slint-compiler".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let config = slint_build::CompilerConfiguration::new()
                .with_style("fluent".into())
                .with_edition((1, 19));
            slint_build::compile_with_config("ui/result.slint", config)
        })
        .unwrap_or_else(|error| panic!("无法启动 Slint 编译线程：{error}"))
        .join()
        .unwrap_or_else(|_| panic!("Slint 编译线程异常退出"))
        .unwrap_or_else(|error| panic!("result.slint 编译失败：{error}"));
}
