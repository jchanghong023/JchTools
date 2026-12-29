#[cfg(any(feature = "live", feature = "live-background"))]
mod dev_bindings;
#[cfg(all(feature = "gui", not(feature = "live")))]
#[path = "../../build_support/slint_config.rs"]
mod slint_config;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(any(feature = "gui", feature = "live-background"))]
    {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("界面包必须位于仓库的 crates/ui 下");
        println!(
            "cargo:rerun-if-changed={}",
            root.join("resources/app-icon.png").display()
        );
        #[cfg(any(feature = "live", feature = "live-background"))]
        embed(root);
        #[cfg(all(feature = "gui", not(feature = "live")))]
        {
            println!("cargo:rerun-if-changed=../../build_support/slint_config.rs");
            let config = slint_config::compiler_configuration()
                .with_debug_info(cfg!(feature = "mcp-debug-info"));
            slint_build::compile_with_config(root.join("ui/app.slint"), config)
                .unwrap_or_else(|error| panic!("Slint UI 编译失败：{error}"));
        }
    }
}

#[cfg(any(feature = "live", feature = "live-background"))]
fn embed(root: &std::path::Path) {
    use std::{fmt::Write, fs, path::PathBuf};
    println!("cargo:rerun-if-changed=dev_bindings.rs");
    println!("cargo:rustc-env=JCH_LIVE_ROOT={}", root.display());
    let mut files = Vec::new();
    let mut code = String::new();
    if cfg!(feature = "live") {
        code.push_str(&dev_bindings::generate(&root.join("ui")));
        for dir in ["ui", "ui/pages"] {
            for entry in fs::read_dir(root.join(dir)).expect("读取界面目录") {
                let path = entry.expect("读取界面文件").path();
                if path.extension().is_some_and(|ext| ext == "slint") {
                    files.push(path);
                }
            }
        }
    } else {
        files
            .extend(["ui/theme.slint", "ui/widgets.slint", "ui/model.slint"].map(|p| root.join(p)));
    }
    if cfg!(feature = "live-background") {
        let path = root.join("apps/background/ui/result.slint");
        code.push_str(&dev_bindings::generate_background(&path));
        files.push(path);
    }
    files.sort();
    code.push_str(
        "fn embedded_source(relative: &str) -> Option<&'static str> { match relative {\n",
    );
    for file in files {
        println!("cargo:rerun-if-changed={}", file.display());
        let relative = file
            .strip_prefix(root)
            .expect("界面文件不在仓库内")
            .to_string_lossy()
            .replace('\\', "/");
        writeln!(code, "{relative:?} => Some(include_str!({file:?})),").expect("生成内嵌资源表");
    }
    code.push_str("_ => None, } }\n");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("构建输出目录"));
    fs::write(out.join("bindings.rs"), code).expect("写入界面绑定");
}
