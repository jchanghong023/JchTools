use super::*;

fn review_remediation_run(command: &mut Command) -> std::process::ExitStatus {
    review_remediation_run_logged(command, None)
}

fn review_remediation_print_command_log(path: &Path) {
    use std::io::{Read, Seek, SeekFrom};
    // 子进程直接写文件而非 pipe；失败时只展示末尾 64 KiB，避免阻塞或无界读取。
    let output = (|| -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(path)?;
        let start = file.metadata()?.len().saturating_sub(64 * 1024);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(64 * 1024).read_to_end(&mut bytes)?;
        Ok(bytes)
    })();
    match output {
        Ok(bytes) => eprintln!(
            "编译日志 {}（末尾至多 64 KiB）：\n{}",
            path.display(),
            String::from_utf8_lossy(&bytes)
        ),
        Err(error) => eprintln!("无法读取编译日志 {}：{error}", path.display()),
    }
}

fn review_remediation_run_logged(
    command: &mut Command,
    log: Option<&Path>,
) -> std::process::ExitStatus {
    use std::os::windows::process::CommandExt;
    command.stdin(Stdio::null());
    if let Some(path) = log {
        let output = std::fs::File::create(path).unwrap();
        command
            .stdout(Stdio::from(output.try_clone().unwrap()))
            .stderr(Stdio::from(output));
    } else {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let mut child = command
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW；不进入 GUI 路由。
        .spawn()
        .unwrap_or_else(|error| panic!("无法启动隔离命令 {command:?}：{error}"));
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            if !status.success() {
                if let Some(path) = log {
                    eprintln!("编译子进程退出：{status}，真实退出码：{:?}", status.code());
                    review_remediation_print_command_log(path);
                }
            }
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let status = child.wait();
            if let Some(path) = log {
                eprintln!("编译子进程超过 90 秒，终止后等待结果：{status:?}");
                review_remediation_print_command_log(path);
            }
            panic!("隔离内部命令或安装工具超时，已终止调用进程");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn review_remediation_p3_22_saved_interval_is_not_effective_interval() {
    let name =
        "review_remediation::review_remediation_p3_22_saved_interval_is_not_effective_interval";
    if !isolated_case(name) {
        return;
    }
    let (isolated, _) = Isolation::new();
    codeagent::save_interval("2").unwrap();
    let connection =
        rusqlite::Connection::open(isolated.root.path().join("config.sqlite3")).unwrap();
    let mut stored = codeagent::Status {
        running: true,
        pid: Some(123),
        interval_seconds: 60,
        last_check: Some("synthetic-safe-check-time".into()),
        result: CheckResult::Unchanged,
    };
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('codeagent_status',?1)",
            [serde_json::to_string(&stored).unwrap()],
        )
        .unwrap();
    // P3-22：同一真实数据库的已保存值 2 与后台有效值 60 必须分别返回。
    let (state, saved, _) = codeagent::status_with_settings().unwrap();
    assert_eq!(state.interval_seconds, 60, "后台有效值不能被已保存值覆盖");
    assert_eq!(saved, 2);
    assert!(
        !state.running && state.pid.is_none(),
        "陈旧状态不能伪报后台存活"
    );
    assert_eq!(state.result, CheckResult::Unchanged);
    assert_eq!(state.last_check, stored.last_check);
    stored.interval_seconds = 0;
    connection
        .execute(
            "UPDATE app_settings SET value=?1 WHERE key='codeagent_status'",
            [serde_json::to_string(&stored).unwrap()],
        )
        .unwrap();
    let (state, saved, _) = codeagent::status_with_settings().unwrap();
    assert_eq!(state.interval_seconds, 2);
    assert_eq!(saved, 2);
}

#[test]
fn review_remediation_p3_29_maintenance_releases_detached_image() {
    let name = "review_remediation::review_remediation_p3_29_maintenance_releases_detached_image";
    if !isolated_case(name) {
        return;
    }
    let (isolated, source) = Isolation::new();
    let token = "synthetic-review-remediation-maintenance";
    credentials(&source, &protect(token));
    codeagent::save_interval("1").unwrap();
    let image = isolated.root.path().join("JchTools.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_JchTools"), &image).unwrap();
    // CA-08：未运行/失效请求幂等；旧请求不能让之后正常启动的服务立即退出。
    let stop_request = isolated.root.path().join("codeagent-service.stop");
    std::fs::write(&stop_request, b"stale").unwrap();
    for _ in 0..2 {
        assert!(review_remediation_run(
            Command::new(&image).args(["--codeagent-service", "--stop"]),
        )
        .success());
    }
    std::fs::write(&stop_request, b"stale").unwrap();
    let host = review_remediation_run(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "codeagent_spawning_host", "--nocapture"])
            .env("JCHTOOLS_CODEAGENT_HOST_TEST", "1")
            .env("JCHTOOLS_CODEAGENT_TEST_EXE", &image),
    );
    assert!(host.success(), "临时运行镜像的正常宿主必须成功退出");
    let first = codeagent::status().unwrap();
    assert!(first.running && first.pid.is_some());
    // P3-29 / CA-05：宿主已退出，后台仍执行后续检查，不得把常驻当成缺陷。
    wait_for(|| {
        codeagent::status().is_ok_and(|state| {
            state.running && state.pid == first.pid && state.last_check != first.last_check
        })
    });
    assert_eq!(registry_value(&isolated.registry), (REG_SZ, wide(token)));
    assert!(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&image)
            .is_err(),
        "运行镜像必须真实被独立后台占用"
    );
    // CA-08 / P3-29：维护退出不依赖 SQLite 即时可写；等待自然退出后才能换/删 EXE。
    let storage = rusqlite::Connection::open(isolated.root.path().join("config.sqlite3")).unwrap();
    storage.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let stopped =
        review_remediation_run(Command::new(&image).args(["--codeagent-service", "--stop"]));
    assert!(stopped.success(), "维护命令必须等待原后台退出并报告成功");
    storage.execute_batch("ROLLBACK").unwrap();
    drop(storage);
    assert!(
        !codeagent::status().unwrap().running,
        "维护命令返回后原后台必须已经释放单实例锁"
    );
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(isolated.root.path().join("codeagent-service.lock"))
        .unwrap();
    lock.try_lock_exclusive().unwrap();
    FileExt::unlock(&lock).unwrap();
    // 不仅查询状态：安装替换/卸载删除需要真实可写、可删除的运行镜像。
    let replacement = b"synthetic replacement image";
    std::fs::write(&image, replacement).unwrap();
    assert_eq!(std::fs::read(&image).unwrap().as_slice(), replacement);
    // 立即覆盖已证明运行镜像释放；覆盖后的新文件仍可能短暂遇到 Windows 共享冲突。
    // 仅等待共享冲突消退，不放宽覆盖断言，也不吞掉其它删除错误。
    wait_for(|| match std::fs::remove_file(&image) {
        Ok(()) => true,
        Err(error) if error.raw_os_error() == Some(32) => false,
        Err(error) => panic!("删除已替换的隔离测试镜像失败：{error}"),
    });
    assert!(!image.exists());
}

struct ReviewRemediationInstaller {
    root: PathBuf,
    app_id: String,
}

impl ReviewRemediationInstaller {
    // P-01：使用固定 UTC 时间戳，隔离安装和升级均打开实际带版本的产物。
    fn package_suffix() -> String {
        let version = env!("CARGO_PKG_VERSION");
        let display = version.strip_suffix(".0").unwrap_or(version);
        format!("{display}-20261216-030405")
    }

    fn prepare(root: &Path) -> Self {
        let fixture = Self {
            root: root.to_owned(),
            // 保持在 Inno 的 AppId 长度限制内，否则卸载键名会被截短并追加散列。
            app_id: format!("JchTools-test-{}", uuid::Uuid::new_v4()),
        };
        std::fs::create_dir(root.join("package")).unwrap();
        std::fs::create_dir(root.join("setup")).unwrap();
        std::fs::copy(
            env!("CARGO_BIN_EXE_JchTools"),
            root.join("package/JchTools.exe"),
        )
        .unwrap();
        // 不调用 OCR；这个惰性载荷只证明 WindowsApps 写入确实隔离在临时根。
        std::fs::write(
            root.join("package/jchocr.exe"),
            b"synthetic isolated OCR payload",
        )
        .unwrap();
        std::fs::write(root.join("package/snap-ocr-worker.exe"), b"isolated worker").unwrap();
        // CA-08 只验安装维护链路：补齐安装器要求的合成基础布局，不作为 OCR 验收证据。
        let runtime = root.join("package/xberg");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::write(
            runtime.join("xberg.exe"),
            b"synthetic isolated Xberg payload",
        )
        .unwrap();
        std::fs::write(
            runtime.join("jchtools-xberg-release.json"),
            br#"{"fixture":"codeagent installer lifecycle; not OCR evidence"}"#,
        )
        .unwrap();
        fixture.build();
        fixture
    }

    fn build(&self) {
        let compiler = std::env::var_os("JCHTOOLS_TEST_ISCC")
            .map(PathBuf::from)
            .or_else(|| {
                ["PROGRAMFILES(X86)", "PROGRAMFILES"]
                    .into_iter()
                    .filter_map(std::env::var_os)
                    .map(|root| PathBuf::from(root).join("Inno Setup 6/ISCC.exe"))
                    .find(|path| path.is_file())
            })
            .or_else(|| {
                std::env::var_os("LOCALAPPDATA")
                    .map(|root| PathBuf::from(root).join("Programs/Inno Setup 6/ISCC.exe"))
                    .filter(|path| path.is_file())
            })
            .unwrap_or_else(|| PathBuf::from("ISCC.exe"));
        let log = self.root.join("iscc-build.log");
        let compiled = review_remediation_run_logged(
            Command::new(&compiler)
                .arg("/Q")
                .arg(format!(
                    "/DSourceDir={}",
                    self.root.join("package").display()
                ))
                .arg(format!("/DOutputDir={}", self.root.join("setup").display()))
                .arg(concat!("/DVersion=", env!("CARGO_PKG_VERSION")))
                .arg(format!("/DPackageSuffix={}", Self::package_suffix()))
                .arg(format!("/DReviewRemediationRoot={}", self.root.display()))
                .arg(format!("/DReviewRemediationAppId={}", self.app_id))
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("installer/JchTools.iss")),
            Some(&log),
        );
        assert!(
            compiled.success(),
            "前提失败：ISCC 编译真实隔离安装脚本失败（尚未安装或启动 legacy）；编译器={}，退出状态={compiled}，真实退出码={:?}，日志={}",
            compiler.display(),
            compiled.code(),
            log.display(),
        );
    }

    fn install(&self, log: &str) -> std::process::ExitStatus {
        review_remediation_run(&mut self.install_command(log))
    }

    fn install_command(&self, log: &str) -> Command {
        let mut command = Command::new(self.root.join(format!(
            "setup/秒启工具箱-安装版-x64-{}.exe",
            Self::package_suffix()
        )));
        command
            .args([
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/NOCLOSEAPPLICATIONS",
                "/NORESTARTAPPLICATIONS",
                "/NOICONS",
                "/TASKS=",
            ])
            .arg(format!("/DIR={}", self.root.join("installed").display()))
            .arg(format!("/LOG={}", self.root.join(log).display()));
        command
    }

    fn uninstall(&self) -> std::process::ExitStatus {
        review_remediation_run(
            Command::new(self.root.join("installed/unins000.exe"))
                .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
                .arg(format!(
                    "/LOG={}",
                    self.root.join("uninstall.log").display()
                )),
        )
    }

    fn start_service(&self) {
        let state =
            codeagent::ensure_started_for_test(self.root.join("installed/JchTools.exe")).unwrap();
        assert!(state.running && state.pid.is_some());
        wait_for(|| {
            codeagent::status()
                .is_ok_and(|state| state.running && state.result == CheckResult::Unchanged)
        });
    }
}

impl Drop for ReviewRemediationInstaller {
    fn drop(&mut self) {
        // 失败也只清理本场景：生产维护路径释放镜像，再运行随机 AppId 的卸载器。
        let _ = codeagent::stop();
        let uninstaller = self.root.join("installed/unins000.exe");
        if uninstaller.is_file() {
            use std::os::windows::process::CommandExt;
            if let Ok(mut child) = Command::new(uninstaller)
                .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
                .creation_flags(0x0800_0000)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let deadline = Instant::now() + Duration::from_secs(20);
                while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let key = format!(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{}_is1",
            self.app_id
        );
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&key).as_ptr()) };
        let location = format!(r"Software\JchTools-Review-{}", self.app_id);
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&location).as_ptr()) };
    }
}

// O-15 / P-05 / P-17：隔离验证新装、升级、占用保护与卸载，不接触真实启动项或协议。
#[test]
fn installer_redirects_only_its_own_snap_autostart() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::System::Registry::{
        RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, RRF_RT_REG_SZ,
    };

    if !isolated_case("review_remediation::installer_redirects_only_its_own_snap_autostart") {
        return;
    }
    let (isolated, _) = Isolation::new();
    let installer = ReviewRemediationInstaller::prepare(isolated.root.path());
    assert!(installer.install("initial.log").success());
    let root_key = format!(r"Software\JchTools-Review-{}", installer.app_id);
    let key = wide(&root_key);
    let read_key = |key: &[u16], name: &str| {
        let mut buffer = [0u16; 1024];
        let mut bytes = std::mem::size_of_val(&buffer) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                wide(name).as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return None;
        }
        assert_eq!(status, ERROR_SUCCESS);
        Some(String::from_utf16(&buffer[..bytes as usize / 2 - 1]).unwrap())
    };
    let read = |name: &str| read_key(&key, name);
    let name = "JchToolsSnapOcr";
    let set = |command: &str| {
        let value = wide(command);
        assert_eq!(
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    wide(name).as_ptr(),
                    REG_SZ,
                    value.as_ptr().cast(),
                    std::mem::size_of_val(value.as_slice()) as u32,
                )
            },
            ERROR_SUCCESS
        );
    };
    let redirect = |log: &str| {
        let old = read("InstallDir").unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(Path::new(&old).join("snap-ocr-worker.exe"))
            .unwrap();
        assert!(installer.install(log).success());
        drop(lock);
        let active = read("InstallDir").unwrap();
        assert_ne!(active, old);
        assert!(Path::new(&active).join("snap-ocr-worker.exe").is_file());
        active
    };
    let command = |dir: &str| format!(r#""{dir}\snap-ocr-worker.exe" --service--autostart"#);
    let activate = |dir: &str| format!(r#""{dir}\JchTools.exe" --update-activation "%1""#);
    let protocol_key = wide(&format!(r"{root_key}\jchtools-update\shell\open\command"));
    let app_key = wide(&format!(r"{root_key}\AppUserModelId\JchTools.Update"));
    let initial = read("InstallDir").unwrap();
    let marker_time = |dir: &str| {
        std::fs::metadata(Path::new(dir).join("update-installed"))
            .unwrap()
            .modified()
            .unwrap()
    };
    let installed_at = marker_time(&initial);
    assert_eq!(read(name), Some(command(&initial)));
    assert_eq!(read_key(&protocol_key, ""), Some(activate(&initial)));
    assert_eq!(
        read_key(&app_key, "IconUri").as_deref(),
        Some(format!(r"{initial}\JchTools.exe").as_str())
    );

    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(Path::new(&initial).join("snap-ocr-worker.exe"))
        .unwrap();
    assert!(
        !review_remediation_run(
            installer
                .install_command("app-update-locked.log")
                .arg("/JchUpdate"),
        )
        .success(),
        "应用内更新遇到占用必须拒绝，而非切换到另一目录"
    );
    drop(lock);
    let log = std::fs::read_to_string(isolated.root.path().join("app-update-locked.log")).unwrap();
    assert!(
        log.contains("无法替换") && log.contains("snap-ocr-worker.exe"),
        "未按占用文件拒绝更新：{log}"
    );
    assert_eq!(read("InstallDir").as_deref(), Some(initial.as_str()));
    assert_eq!(
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), wide(name).as_ptr()) },
        ERROR_SUCCESS
    );
    let original = redirect("disabled.log");
    assert_eq!(marker_time(&original), installed_at, "迁移不能重置更新计时");
    assert_eq!(read(name), None);
    set(&command(&original));
    let active = redirect("enabled.log");
    assert_eq!(read(name), Some(command(&active)));
    assert_eq!(read_key(&protocol_key, ""), Some(activate(&active)));
    let other = command(r"C:\Portable");
    set(&other);
    redirect("portable.log");
    assert_eq!(read(name), Some(other.clone()));
    assert!(installer.uninstall().success());
    // Inno 第一阶段在删除卸载器后即返回，第二阶段才执行 usPostUninstall。
    wait_for(|| read("InstallDir").is_none());
    assert_eq!(read(name), Some(other));
    assert_eq!(read_key(&protocol_key, ""), None);
    assert_eq!(read_key(&app_key, "IconUri"), None);
}

#[test]
fn review_remediation_p3_29_installer_upgrade_stops_original_service() {
    let name =
        "review_remediation::review_remediation_p3_29_installer_upgrade_stops_original_service";
    if !isolated_case(name) {
        return;
    }
    let (isolated, source) = Isolation::new();
    credentials(&source, &protect("synthetic-review-upgrade"));
    codeagent::save_interval("1").unwrap();
    let installer = ReviewRemediationInstaller::prepare(isolated.root.path());
    assert!(installer.install("initial-install.log").success());
    assert_eq!(
        std::fs::read(isolated.root.path().join("WindowsApps/jchocr.exe"))
            .unwrap()
            .as_slice(),
        b"synthetic isolated OCR payload"
    );
    installer.start_service();
    let payload = isolated.root.path().join("package/JchTools.exe");
    let mut replacement = std::fs::read(&payload).unwrap();
    replacement.extend_from_slice(b"synthetic-review-remediation-upgrade-overlay");
    std::fs::write(&payload, &replacement).unwrap();

    // P2-06 / P-05：[Files] 也复制空目录；只限制隔离目录自身的 FILE_ADD_SUBDIRECTORY。
    let installed = isolated.root.path().join("installed");
    // P-01/P-05：覆盖安装和切换目录后，快捷方式所用的独立图标都要随新版落地。
    let icon_name = format!("app-{}.ico", ReviewRemediationInstaller::package_suffix());
    let icon = include_bytes!("../../resources/app.ico");
    std::fs::write(installed.join(&icon_name), b"stale icon").unwrap();
    let xberg = installed.join("xberg");
    let nested = xberg.join("review-empty");
    std::fs::create_dir(isolated.root.path().join("package/xberg/review-empty")).unwrap();
    std::fs::create_dir(&nested).unwrap();
    let deny_subdir = |directory: &Path| {
        assert!(review_remediation_run(
            Command::new("icacls.exe")
                .arg(directory)
                .args(["/deny", "*S-1-1-0:(AD)",])
        )
        .success());
    };
    deny_subdir(&installed);
    deny_subdir(&xberg);
    let probe = xberg.join("write-probe");
    std::fs::write(&probe, b"write probe").unwrap();
    std::fs::remove_file(probe).unwrap();
    assert_eq!(
        std::fs::create_dir(xberg.join("mkdir-probe"))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    installer.build();
    // P3-29：真实安装器执行升级；禁用 RM 代停，必须由安装脚本请求生产维护退出。
    let upgraded = installer.install("upgrade-install.log");
    assert!(
        upgraded.success(),
        "安装器必须通过维护退出完成被占用 EXE 的升级"
    );
    assert!(
        !codeagent::status().unwrap().running,
        "安装替换前必须停止原后台，而非仅安排重启或忽略占用"
    );
    assert_eq!(
        std::fs::read(installed.join("JchTools.exe")).unwrap(),
        replacement,
        "不需要新建目录时，必须就地升级并替换运行镜像"
    );

    assert_eq!(
        std::fs::read(installed.join(&icon_name)).unwrap(),
        icon.as_slice()
    );

    std::fs::remove_dir(&nested).unwrap();
    assert_eq!(
        installer.install("mkdir-denied.log").code(),
        Some(7),
        "旧目录和回退目录都无法建目录时，必须在预检阶段拒绝"
    );
    let log = std::fs::read_to_string(isolated.root.path().join("mkdir-denied.log")).unwrap();
    assert!(log.contains("目录创建权限不足："), "{log}");
    assert!(!nested.exists());

    assert!(review_remediation_run(
        Command::new("icacls.exe")
            .arg(&installed)
            .args(["/remove:d", "*S-1-1-0"])
    )
    .success());
    assert!(installer.install("mkdir-fallback.log").success());
    assert!(!nested.exists(), "不能在有权限问题的旧目录继续写入");
    assert!(
        std::fs::read_dir(&installed)
            .unwrap()
            .map(|entry| entry.unwrap())
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("秒启工具箱-update-")
                    && entry.path().join("xberg/review-empty").is_dir()
                    && std::fs::read(entry.path().join(&icon_name)).unwrap() == icon.as_slice()
                    && std::fs::read(entry.path().join("JchTools.exe")).unwrap() == replacement
            }),
        "回退目录必须包含缺失的空子目录和完整新版"
    );
}

#[test]
fn review_remediation_p3_29_uninstaller_stops_original_service() {
    let name = "review_remediation::review_remediation_p3_29_uninstaller_stops_original_service";
    if !isolated_case(name) {
        return;
    }
    let (isolated, source) = Isolation::new();
    credentials(&source, &protect("synthetic-review-uninstall"));
    codeagent::save_interval("1").unwrap();
    let installer = ReviewRemediationInstaller::prepare(isolated.root.path());
    assert!(installer.install("initial-install.log").success());
    installer.start_service();
    // P3-29：真实 Inno 卸载消费者，不能用直接调用 stop 冒充卸载链路。
    let removed = installer.uninstall();
    assert!(removed.success(), "卸载器必须通过维护退出成功删除程序");
    assert!(
        !codeagent::status().unwrap().running,
        "卸载完成后原后台不得继续持有运行镜像"
    );
    // 卸载器返回前已确认后台退出并提交删除；被删进程映像仍有内核拆除窗口
    // （同 wait_for_image_teardown 口径），有界等待删除落盘，超时仍存在才判失败。
    wait_for_uninstall_removal(
        &isolated.root.path().join("installed/JchTools.exe"),
        "卸载必须真实删除主 EXE，而非留下占用文件",
    );
    wait_for_uninstall_removal(
        &isolated.root.path().join("WindowsApps/jchocr.exe"),
        "卸载必须真实删除 WindowsApps 命令副本",
    );
}

// P-05 / SPL-02：卸载器须先释放实际安装镜像；停止失败时不得删除程序。
#[test]
fn uninstaller_stops_installed_pressure_and_snap_worker_or_keeps_payload() {
    const NAME: &str =
        "review_remediation::uninstaller_stops_installed_pressure_and_snap_worker_or_keeps_payload";
    const SNAP_READY: &str = "JCHTOOLS_TEST_UNINSTALL_SNAP_READY";
    const PRESSURE_MODE: &str = "--system-pressure-service";

    if !isolated_case(NAME) {
        return;
    }
    let (isolated, _) = Isolation::new();
    let root = isolated.root.path();
    let installer = ReviewRemediationInstaller::prepare(root);
    assert!(installer.install("initial-install.log").success());
    let installed = root.join("installed");
    let main = installed.join("JchTools.exe");
    let worker = installed.join("snap-ocr-worker.exe");
    let cli = root.join("WindowsApps/jchocr.exe");
    // 便携副本即使位于安装目录的子目录内，也不能按前缀或进程名一并结束。
    let portable = installed.join("portable");
    std::fs::create_dir(&portable).unwrap();
    let portable_worker = portable.join("snap-ocr-worker.exe");
    // 测试运行器把未知参数报成 101，不等于旧截图后台明确返回的“不支持”码 2。
    // 使用无头可执行夹具保留真实的维护退出边界，不注册热键、不加载模型。
    let fixture = root.join("snap-maintenance-fixture.rs");
    let fixture_exe = root.join("snap-maintenance-fixture.exe");
    std::fs::write(
        &fixture,
        r#"#![windows_subsystem = "windows"]
fn main() {
    if std::env::args().nth(1).as_deref() == Some("--maintenance-stop") {
        let root = std::path::PathBuf::from(
            std::env::var_os("JCHTOOLS_TEST_STATE_DIR").expect("isolated fixture root"),
        );
        std::process::exit(if root.join("snap-maintenance-busy").exists() { 1 } else { 2 });
    }
    let ready = std::env::var_os("JCHTOOLS_TEST_UNINSTALL_SNAP_READY").expect("ready marker");
    std::fs::write(ready, b"ready").unwrap();
    loop {
        std::thread::park();
    }
}
"#,
    )
    .unwrap();
    let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compiled = review_remediation_run(
        Command::new(compiler)
            .arg("--edition=2021")
            .arg(&fixture)
            .arg("-o")
            .arg(&fixture_exe),
    );
    assert!(compiled.success(), "必须能编译无头截图维护夹具");
    let start_snap = |image: &Path, marker: &str| {
        let ready = root.join(marker);
        std::fs::copy(&fixture_exe, image).unwrap();
        let process = ReviewRemediationProcess::spawn(Command::new(image).env(SNAP_READY, &ready));
        wait_for(|| ready.is_file());
        process
    };
    let mut portable_snap = start_snap(&portable_worker, "portable-snap.ready");
    let start_pressure = |image: &Path, csv: &str| {
        let process = ReviewRemediationProcess::spawn(
            Command::new(image)
                .arg(PRESSURE_MODE)
                .env("JCHTOOLS_TEST_SYSTEM_PRESSURE_OUTPUT", root.join(csv)),
        );
        let pid = process.0.id().to_string();
        wait_for(|| {
            std::fs::read_to_string(root.join("system-pressure.ready"))
                .is_ok_and(|ready| ready == pid)
        });
        process
    };

    let mut pressure = start_pressure(&main, "installed-pressure.csv");
    // 真实 stop 打不开启停锁；后台仍正常采样。失败不能降级为强制杀掉压力进程。
    let control_lock = root.join("system-pressure-control.lock");
    std::fs::create_dir(&control_lock).unwrap();
    assert!(!installer.uninstall().success(), "停后台失败必须阻止卸载");
    assert!(
        pressure.wait(Duration::ZERO).is_none(),
        "不应强制终止压力后台"
    );
    assert!(
        main.is_file() && worker.is_file() && cli.is_file(),
        "卸载不得部分删除载荷"
    );
    std::fs::remove_dir(control_lock).unwrap();

    let mut snap = start_snap(&worker, "installed-snap.ready");
    let busy = root.join("snap-maintenance-busy");
    std::fs::write(&busy, b"busy").unwrap();
    assert!(
        !installer.uninstall().success(),
        "新版统一后台拒绝停止时不得卸载"
    );
    assert!(
        snap.wait(Duration::ZERO).is_none(),
        "不得把忙碌当成旧版强制结束"
    );
    assert!(main.is_file() && worker.is_file() && cli.is_file());
    std::fs::remove_file(busy).unwrap();
    assert!(installer.uninstall().success());
    assert!(pressure
        .wait(Duration::ZERO)
        .is_some_and(|status| status.success()));
    assert!(
        snap.wait(Duration::ZERO).is_some(),
        "本安装的截图后台必须退出"
    );
    assert!(
        portable_snap.wait(Duration::ZERO).is_none(),
        "不得停止便携截图后台"
    );
    wait_for_uninstall_removal(&main, "卸载必须删除主程序");
    wait_for_uninstall_removal(&worker, "卸载必须删除截图后台");
    wait_for_uninstall_removal(&cli, "卸载必须删除 WindowsApps 命令");

    // 卸载与便携压力后台共享状态根，但没有任何安装版压力后台，不能发全局停止请求。
    wait_for_uninstall_removal(
        &installed.join("unins000.exe"),
        "重装前须等卸载器完成自删除",
    );
    assert!(installer.install("second-install.log").success());
    let portable_main = portable.join("JchTools.exe");
    std::fs::copy(&main, &portable_main).unwrap();
    let mut portable_pressure = start_pressure(&portable_main, "portable-pressure.csv");
    assert!(installer.uninstall().success());
    assert!(
        portable_pressure.wait(Duration::ZERO).is_none(),
        "不得停止便携压力后台"
    );
    assert!(
        portable_snap.wait(Duration::ZERO).is_none(),
        "不得停止便携截图后台"
    );
    wait_for_uninstall_removal(&main, "卸载必须删除重装后的主程序");
}

/// 只拥有本用例直接创建的子进程；失败展开时也回收排队的服务/安装器。
struct ReviewRemediationProcess(std::process::Child);

impl ReviewRemediationProcess {
    fn spawn(command: &mut Command) -> Self {
        use std::os::windows::process::CommandExt;
        Self(
            command
                .creation_flags(0x0800_0000)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn wait(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };
        let result = unsafe {
            WaitForSingleObject(
                self.0.as_raw_handle().cast(),
                u32::try_from(timeout.as_millis()).unwrap(),
            )
        };
        match result {
            WAIT_OBJECT_0 => Some(self.0.wait().unwrap()),
            WAIT_TIMEOUT => None,
            _ => panic!("等待本用例子进程句柄失败"),
        }
    }
}

impl Drop for ReviewRemediationProcess {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

/// 外部旧程序边界，不复刻旧产品：认识 service、忽略 stop，直到测试主动放行。
struct ReviewRemediationLegacy {
    image: PathBuf,
    started: PathBuf,
    release: PathBuf,
    released: bool,
}

impl ReviewRemediationLegacy {
    fn prepare(root: &Path) -> Self {
        let fixture = Self {
            image: root.join("legacy-fixture.exe"),
            started: root.join("legacy-started"),
            release: root.join("legacy-release"),
            released: false,
        };
        let source = root.join("legacy-fixture.rs");
        std::fs::write(
            &source,
            r#"#![windows_subsystem = "windows"]
fn main() {
    if std::env::args().nth(1).as_deref() != Some("--codeagent-service") {
        std::process::exit(2);
    }
    let root = std::path::PathBuf::from(
        std::env::var_os("JCHTOOLS_TEST_STATE_DIR").expect("isolated fixture root"),
    );
    let release = root.join("legacy-release");
    std::fs::write(root.join("legacy-starting"), std::process::id().to_string()).unwrap();
    std::fs::rename(root.join("legacy-starting"), root.join("legacy-started")).unwrap();
    while !release.exists() && root.exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
"#,
        )
        .unwrap();
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let compiled = review_remediation_run(
            Command::new(compiler)
                .arg("--edition=2021")
                .arg("--crate-name=codeagent_legacy_boundary")
                .arg(&source)
                .arg("-o")
                .arg(&fixture.image),
        );
        assert!(compiled.success(), "前提失败：必须能编译受控旧程序边界");
        fixture
    }

    fn release_and_wait(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0,
            System::Threading::{
                OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
                PROCESS_TERMINATE,
            },
        };
        // 先打开仍等 release 的 fixture，再放行，避免 PID 复用误指向其他进程。
        let process = std::fs::read_to_string(&self.started)
            .ok()
            .and_then(|pid| pid.parse::<u32>().ok())
            .and_then(|pid| {
                let handle =
                    unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
                (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle.cast()) })
            });
        let _ = std::fs::write(&self.release, b"release");
        if let Some(process) = process {
            let handle = process.as_raw_handle().cast();
            if unsafe { WaitForSingleObject(handle, 10_000) } != WAIT_OBJECT_0 {
                // 仅失败清理本测试合成 fixture，绝不用于停止产品后台。
                unsafe {
                    TerminateProcess(handle, 1);
                    WaitForSingleObject(handle, 10_000);
                }
            }
        }
    }
}

impl Drop for ReviewRemediationLegacy {
    fn drop(&mut self) {
        self.release_and_wait();
    }
}

#[test]
fn review_remediation_p3_29_cold_legacy_upgrade_does_not_launch_old_image() {
    let name = "review_remediation::review_remediation_p3_29_cold_legacy_upgrade_does_not_launch_old_image";
    if !isolated_case(name) {
        return;
    }
    let (isolated, _) = Isolation::new();
    let installer = ReviewRemediationInstaller::prepare(isolated.root.path());
    assert!(installer.install("initial-install.log").success());
    let mut legacy = ReviewRemediationLegacy::prepare(isolated.root.path());
    let installed = isolated.root.path().join("installed/JchTools.exe");
    std::fs::copy(&legacy.image, &installed).unwrap();
    assert!(
        !codeagent::status().unwrap().running,
        "旧版本必须是 cold 状态"
    );
    let replacement = std::fs::read(isolated.root.path().join("package/JchTools.exe")).unwrap();
    let mut upgrade =
        ReviewRemediationProcess::spawn(&mut installer.install_command("cold-legacy-upgrade.log"));
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut launched_legacy = false;
    let upgraded = loop {
        if legacy.started.exists() {
            launched_legacy = true;
            // 错误实现会卡在 ewWaitUntilTerminated；主动放行再断言，红证不能留下进程。
            legacy.release_and_wait();
        }
        if let Some(status) = upgrade.wait(Duration::from_millis(50)) {
            break status;
        }
        assert!(Instant::now() < deadline, "隔离旧版升级未在有界时间内完成");
    };
    legacy.release_and_wait();
    assert!(upgraded.success(), "cold 旧版本升级必须正常完成");
    assert_eq!(
        std::fs::read(&installed).unwrap(),
        replacement,
        "必须真正换为新镜像"
    );
    assert_eq!(
        std::fs::read(isolated.root.path().join("WindowsApps/jchocr.exe")).unwrap(),
        b"synthetic isolated OCR payload",
    );
    assert!(
        !launched_legacy && !legacy.started.exists(),
        "安装维护不得执行不支持 stop 协议的旧镜像并把 cold 旧后台启动"
    );

    // P-05 / CA-08：外部句柄不共享删除。旧镜像必须保持原样，完整新包自动切换。
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::System::Registry::{RegGetValueW, RRF_RT_REG_SZ};
    let cli = isolated.root.path().join("WindowsApps/jchocr.exe");
    std::fs::copy(&legacy.image, &installed).unwrap();
    let original = std::fs::read(&installed).unwrap();
    let hold = |path: &Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE
            .open(path)
            .unwrap()
    };
    // 固定命令入口若仍为不同内容且不可替换，不能假报成功或写入部分组件。
    std::fs::write(&cli, b"old CLI").unwrap();
    let different_cli = hold(&cli);
    assert_eq!(installer.install("different-cli.log").code(), Some(7));
    assert_eq!(std::fs::read(&installed).unwrap(), original);
    assert_eq!(std::fs::read(&cli).unwrap(), b"old CLI");
    drop(different_cli);
    std::fs::copy(isolated.root.path().join("package/jchocr.exe"), &cli).unwrap();
    let main_lock = hold(&installed);
    let cli_lock = hold(&cli);
    assert!(installer.install("locked-upgrade.log").success());
    assert_eq!(std::fs::read(&installed).unwrap(), original);
    assert_eq!(
        std::fs::read(&cli).unwrap(),
        b"synthetic isolated OCR payload"
    );
    let key = format!(r"Software\JchTools-Review-{}", installer.app_id);
    let mut buffer = [0u16; 1024];
    let mut bytes = std::mem::size_of_val(&buffer) as u32;
    assert_eq!(
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide(&key).as_ptr(),
                wide("InstallDir").as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut bytes,
            )
        },
        ERROR_SUCCESS
    );
    let active = PathBuf::from(String::from_utf16(&buffer[..bytes as usize / 2 - 1]).unwrap());
    assert_eq!(active.parent(), installed.parent());
    assert_eq!(
        std::fs::read(active.join("JchTools.exe")).unwrap(),
        replacement
    );
    assert_eq!(
        std::fs::read(active.join("xberg/xberg.exe")).unwrap(),
        b"synthetic isolated Xberg payload"
    );
    drop((main_lock, cli_lock));
    assert!(!legacy.started.exists());
    assert!(installer.uninstall().success());
    assert!(!active.join("JchTools.exe").exists());
}

#[test]
fn review_remediation_p3_29_service_start_exits_while_maintenance_lock_is_held() {
    let name = "review_remediation::review_remediation_p3_29_service_start_exits_while_maintenance_lock_is_held";
    if !isolated_case(name) {
        return;
    }
    let (isolated, _) = Isolation::new();
    let image = isolated.root.path().join("JchTools.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_JchTools"), &image).unwrap();
    // 与 stop() 相同的真实 Windows 控制锁；不用替身或 sleep 推测进入维护窗口。
    let control = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(isolated.root.path().join("codeagent-service-control.lock"))
        .unwrap();
    control.lock_exclusive().unwrap();
    let mut service =
        ReviewRemediationProcess::spawn(Command::new(&image).arg("--codeagent-service"));
    // 等待的是真实进程退出句柄；控制锁始终未释放，不接受维护后排队复活。
    let exited_while_locked = service.wait(Duration::from_secs(5));
    assert!(
        exited_while_locked.is_some(),
        "服务启动必须在维护锁仍持有时退出，不能等待锁释放后成为新后台"
    );
    assert!(exited_while_locked.unwrap().success());
    assert!(!codeagent::status().unwrap().running);
    FileExt::unlock(&control).unwrap();
    drop(control);
    // 已等待直接入口进程真正退出，后续不存在靠短 sleep 猜测的启动窗口。
    assert!(!codeagent::status().unwrap().running);
    assert!(!isolated.root.path().join("codeagent-service.pid").exists());
    let instance = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(isolated.root.path().join("codeagent-service.lock"))
        .unwrap();
    instance.try_lock_exclusive().unwrap();
    FileExt::unlock(&instance).unwrap();
    wait_for_image_teardown(|| std::fs::write(&image, b"maintenance released image"));
    wait_for_image_teardown(|| std::fs::remove_file(&image));
}

#[test]
fn p05_locked_nested_dll_switches_whole_install() {
    if isolated_case("review_remediation::p05_locked_nested_dll_switches_whole_install") {
        check_nested_dll_upgrade(false);
    }
}

#[test]
fn p05_readonly_nested_dll_switches_whole_install() {
    if isolated_case("review_remediation::p05_readonly_nested_dll_switches_whole_install") {
        check_nested_dll_upgrade(true);
    }
}

fn check_nested_dll_upgrade(readonly: bool) {
    use std::os::windows::fs::OpenOptionsExt;

    let (isolated, _) = Isolation::new();
    let root = isolated.root.path();
    let installer = ReviewRemediationInstaller::prepare(root);
    let relative = "xberg/nested/engine.dll";
    let payload = root.join("package").join(relative);
    std::fs::create_dir_all(payload.parent().unwrap()).unwrap();
    std::fs::write(&payload, b"old runtime").unwrap();
    installer.build();
    assert!(installer.install("initial.log").success());
    let installed = root.join("installed");
    let old = installed.join(relative);
    let original = old.metadata().unwrap().permissions();
    let held = if readonly {
        let mut permissions = original.clone();
        permissions.set_readonly(true);
        std::fs::set_permissions(&old, permissions).unwrap();
        let error = std::fs::OpenOptions::new()
            .write(true)
            .open(&old)
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5));
        None
    } else {
        Some(
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1 | 2)
                .open(&old)
                .unwrap(),
        )
    };
    std::fs::write(&payload, b"new runtime").unwrap();
    installer.build();
    assert!(installer.install("locked-dll.log").success());
    assert_eq!(std::fs::read(&old).unwrap(), b"old runtime");
    let active = std::fs::read_dir(&installed)
        .unwrap()
        .flatten()
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("秒启工具箱-update-")
        })
        .unwrap()
        .path();
    assert_eq!(
        std::fs::read(active.join(relative)).unwrap(),
        b"new runtime"
    );
    for file in [
        "JchTools.exe",
        "snap-ocr-worker.exe",
        "xberg/xberg.exe",
        "close-installed-processes.ps1",
    ] {
        assert!(active.join(file).is_file(), "{file}");
    }
    drop(held);
    if readonly {
        std::fs::set_permissions(&old, original).unwrap();
    }
    assert!(installer.uninstall().success());
}
