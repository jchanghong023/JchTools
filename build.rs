#[cfg(feature = "gui")]
#[path = "build_support/windows_brand.rs"]
mod windows_brand;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "gui")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        windows_brand::embed_dpi_manifest(repo, "JchTools");
        windows_brand::embed(repo, "JchTools", "秒启工具箱");
    }
}
