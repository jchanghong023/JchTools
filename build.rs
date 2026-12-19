#[cfg(feature = "gui")]
#[path = "build_support/windows_brand.rs"]
mod windows_brand;

/// 读取 cargo 注入的环境变量（OUT_DIR / CARGO_MANIFEST_DIR 等）：
/// 这些变量只在构建脚本运行期由 cargo 保证存在，缺失即构建环境损坏，按不可达处理。
#[cfg(feature = "gui")]
fn cargo_env(key: &str) -> String {
    std::env::var(key).unwrap_or_else(|error| panic!("cargo 构建环境缺少 {key}：{error}"))
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "gui")]
    let manifest_dir = std::path::PathBuf::from(cargo_env("CARGO_MANIFEST_DIR"));
    #[cfg(feature = "gui")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=resources/windows.manifest");
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            // manifest 路径只被 gui 装配使用；绑定放块内，关闭 gui 特性时不产生未用变量。
            #[cfg(feature = "gui")]
            {
                let manifest = manifest_dir.join("resources/windows.manifest");
                println!("cargo:rustc-link-arg-bin=JchTools=/MANIFEST:EMBED");
                if manifest.display().to_string().contains(' ') {
                    println!(
                        "cargo:warning=构建路径含空格，MSVC 链接可能失败：{}",
                        manifest.display()
                    );
                }
                println!(
                    "cargo:rustc-link-arg-bin=JchTools=/MANIFESTINPUT:{}",
                    manifest.display()
                );
                windows_brand::embed(&manifest_dir, "JchTools", "秒启工具箱");
            }
        }
    }
}
