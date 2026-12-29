#[cfg(not(feature = "live"))]
#[path = "../../build_support/slint_config.rs"]
mod slint_config;
#[path = "../../build_support/windows_brand.rs"]
mod windows_brand;

// 统一后台的 Slint 编译（截图结果窗，O-21）。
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
        let binary = env!("CARGO_PKG_NAME");
        windows_brand::embed_dpi_manifest(&repo, binary);
        windows_brand::embed(&repo, binary, "秒启工具箱后台");
    }
    #[cfg(not(feature = "live"))]
    std::thread::Builder::new()
        .name("slint-compiler".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            println!("cargo:rerun-if-changed=../../build_support/slint_config.rs");
            slint_build::compile_with_config(
                "ui/result.slint",
                slint_config::compiler_configuration(),
            )
        })
        .unwrap_or_else(|error| panic!("无法启动 Slint 编译线程：{error}"))
        .join()
        .unwrap_or_else(|_| panic!("Slint 编译线程异常退出"))
        .unwrap_or_else(|error| panic!("result.slint 编译失败：{error}"));
}
