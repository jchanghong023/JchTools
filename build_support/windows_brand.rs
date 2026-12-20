/// Windows 图形程序共用用户权限、PerMonitorV2、高 DPI 与长路径声明。
pub(crate) fn embed_dpi_manifest(repo: &std::path::Path, binary: &str) {
    let manifest = repo.join("resources/windows.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rustc-link-arg-bin={binary}=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bin={binary}=/MANIFESTINPUT:{}",
        manifest.display()
    );
}

/// 把 resources/app.ico 作为 Windows 资源编译进 EXE：资源管理器、任务栏和图钉快捷键都用到它。
/// rc.exe 来自 Windows SDK；找不到时只警告（运行时窗口图标仍由 Slint 的 icon 属性设置），不中断构建。
pub(crate) fn embed(repo: &std::path::Path, binary: &str, description: &str) {
    let icon = repo.join("resources/app.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    println!(
        "cargo:rerun-if-changed={}",
        repo.join("build_support/windows_brand.rs").display()
    );
    if !icon.is_file() {
        return;
    }
    let out = std::path::PathBuf::from(
        std::env::var_os("OUT_DIR").unwrap_or_else(|| panic!("Cargo 未提供 OUT_DIR")),
    );
    let rc_file = out.join("jchtools.rc");
    let res_file = out.join("jchtools.res");
    let quoted = icon.display().to_string().replace('\\', "\\\\");
    // rc.exe 对无 BOM 的 .rc 按 ANSI 代码页解析：仓库路径含 CJK 字符时 UTF-8 字节会被
    // 误解码导致资源编译失败。写成带 BOM 的 UTF-16LE，rc.exe 按 Unicode 解析任意路径。
    // 文件描述区分主程序和后台服务，不改变可执行文件名。
    let version = env!("CARGO_PKG_VERSION");
    let numbers = format!(
        "{},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    let rc_text = format!(
        r#"1 ICON "{quoted}"
1 VERSIONINFO
FILEVERSION {numbers}
PRODUCTVERSION {numbers}
FILETYPE 1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "080404B0"
    BEGIN
      VALUE "FileDescription", "{description}\0"
      VALUE "ProductName", "秒启工具箱\0"
      VALUE "FileVersion", "{version}\0"
      VALUE "ProductVersion", "{version}\0"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0804, 1200
  END
END
"#
    );
    let mut rc_bytes: Vec<u8> = vec![0xFF, 0xFE];
    rc_bytes.extend(rc_text.encode_utf16().flat_map(u16::to_le_bytes));
    if let Err(error) = std::fs::write(&rc_file, rc_bytes) {
        println!("cargo:warning=无法写入 rc 资源源文件（{error}），EXE 未嵌入图标");
        return;
    }
    let Some(rc) = find_rc() else {
        println!("cargo:warning=未找到 Windows SDK 的 rc.exe，EXE 未嵌入图标（窗口/任务栏图标仍在运行时可正常显示）");
        return;
    };
    match std::process::Command::new(&rc)
        .args(["/nologo", "/fo"])
        .arg(&res_file)
        .arg(&rc_file)
        .output()
    {
        Ok(output) if output.status.success() => {
            // MSVC 链接参数无法安全携带空格（rustc 会把引号转义成字面量）；路径含空格时
            // 显式告警而不是静默产出坏参数。
            if res_file.display().to_string().contains(' ') {
                println!(
                    "cargo:warning=构建路径含空格，MSVC 链接可能失败：{}",
                    res_file.display()
                );
            }
            println!("cargo:rustc-link-arg-bin={binary}={}", res_file.display());
        }
        Ok(output) => println!(
            "cargo:warning=rc.exe 未能编译图标资源：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) => println!("cargo:warning=无法运行 rc.exe（{error}），EXE 未嵌入图标"),
    }
}

fn find_rc() -> Option<std::path::PathBuf> {
    // 与 process.rs 的 system_tool 防 PATH 劫持口径一致：优先从 Windows SDK 解析 rc.exe；
    // SDK 里找不到时才回退 PATH 并明确告警（PATH 中的同名程序可能是伪造的，
    // 会在构建期执行任意代码并污染产物）。
    let kits = std::env::var_os("ProgramFiles(x86)")
        .map(std::path::PathBuf::from)
        .map(|base| base.join("Windows Kits/10/bin"));
    if let Some(kits) = kits {
        if let Ok(entries) = std::fs::read_dir(&kits) {
            let mut versions: Vec<std::path::PathBuf> = entries
                .filter_map(std::result::Result::ok)
                .map(|entry| entry.path())
                .collect();
            // 按数字元组排序（10.0.22621 > 10.0.19041），不能按字典序（否则 10.0.9 会排在 10.0.10 前面）。
            versions.sort_by_key(|path| {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                name.split('.')
                    .map(|part| part.parse::<u32>().unwrap_or(0))
                    .collect::<Vec<_>>()
            });
            versions.reverse();
            let found = versions
                .into_iter()
                .map(|version| version.join("x64/rc.exe"))
                .find(|candidate| candidate.is_file());
            if found.is_some() {
                return found;
            }
        }
    }
    let names = ["rc.exe"];
    let from_path = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
            .find(|candidate| candidate.is_file())
    });
    if from_path.is_some() {
        println!("cargo:warning=Windows SDK 中未找到 rc.exe，回退使用 PATH 中的 rc.exe（无法排除被伪造的可能，图标嵌入产物可信度降低）");
    }
    from_path
}
