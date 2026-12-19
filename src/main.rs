// 测试骨架保持控制台子系统（not(test)）：GUI 子系统的骨架被 PowerShell `&`
// 直调时不等待、无输出、无退出码，验收阶段会丢日志（回归测试见文件尾）。
#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]
//! JchTools 图形界面入口：全部界面组装在 `jchtools_gui::gui`（保持 bin 为薄壳，便于测试）。
/// 内部后台服务分支共用的骨架：初始化诊断日志并登记进程句柄、建立 FlushOnDrop
/// 兜底后调用服务；失败时先按调用方字段上报 `application_failed`，再统一刷盘，最后以
/// 退出码 1 退出（Err 路径先上报后刷盘，Ok 路径仅刷盘）。
fn run_background<E>(service: impl FnOnce() -> Result<(), E>, report_failure: impl FnOnce(&E)) {
    // P-10：代理进程同样落盘诊断日志（IPC 与引擎生命周期的关键证据）。
    // 句柄登记为进程全局：停止看门狗 exit(0) 前能显式刷盘，serve 返回路径
    // 也统一经 flush_before_exit 落盘（静态量不随进程退出自动析构）。
    if let Some(guard) = jchtools_foundation::xberg_settings::state_dir()
        .ok()
        .as_deref()
        .and_then(jchtools_foundation::logging::init)
    {
        jchtools_foundation::logging::hold_for_process(guard);
    }
    // P-10：guard 存于静态量后不随 panic 展开析构；用本地 RAII 兜住
    // serve() 的 unwind 路径（正常/错误退出路径由下方 flush_before_exit
    // 显式覆盖，两者经同一互斥量幂等）。
    let _flush_on_unwind = jchtools_foundation::logging::FlushOnDrop;
    let served = service();
    if let Err(error) = &served {
        report_failure(error);
    }
    jchtools_foundation::logging::flush_before_exit();
    if served.is_err() {
        std::process::exit(1);
    }
}
fn main() {
    // 性能构建在日志安装前保存入口时刻；GUI 初始化日志后补报，不计入应用常驻时间。
    #[cfg(feature = "perf-tracing")]
    let startup_started = std::time::Instant::now();
    let mode = std::env::args_os().nth(1);
    #[cfg(not(feature = "test-hooks"))]
    if matches!(
        mode.as_deref().and_then(std::ffi::OsStr::to_str),
        Some(
            "--xberg-broker"
                | "--meeting-booking-service"
                | "--scheduled-tasks-service"
                | "--codeagent-service"
                | "--system-pressure-service"
        )
    ) && !matches!(
        std::env::args_os()
            .nth(2)
            .as_deref()
            .and_then(std::ffi::OsStr::to_str),
        Some("--stop" | "--stop-if-idle")
    ) {
        // 安装器仍可向旧版本发维护停止命令，但本版不再提供独立后台启动入口。
        std::process::exit(2);
    }
    // 生产构建与隔离构建可能共用输出路径。隔离调用误启动生产程序时，
    // 必须在初始化日志、访问用户数据、启动预置任务之前拒绝，而不是回退到真实账户。
    if matches!(
        mode.as_deref().and_then(std::ffi::OsStr::to_str),
        Some("--meeting-booking-service" | "--scheduled-tasks-service" | "--codeagent-service")
    ) && std::env::var_os("JCHTOOLS_TEST_STATE_DIR").is_some_and(|root| {
        !cfg!(feature = "test-hooks") || !std::path::Path::new(&root).is_absolute()
    }) {
        std::process::exit(2);
    }
    #[cfg(windows)]
    if matches!(
        mode.as_deref().and_then(std::ffi::OsStr::to_str),
        Some(
            "--meeting-booking-service"
                | "--scheduled-tasks-service"
                | "--codeagent-service"
                | "--system-pressure-service"
        )
    ) && !matches!(
        std::env::args_os()
            .nth(2)
            .as_deref()
            .and_then(std::ffi::OsStr::to_str),
        Some("--stop" | "--stop-if-idle")
    ) {
        match jchtools_foundation::app_exit::register(false) {
            Ok(true) => (),
            Ok(false) => return,
            Err(error) => {
                rfd::MessageDialog::new()
                    .set_title("秒启工具箱")
                    .set_description(format!("无法建立安全退出通道：{error}"))
                    .show();
                return;
            }
        }
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("--meeting-booking-service")) {
        run_background(
            || jchtools_meeting_booking::service(std::env::args().nth(2).as_deref()),
            |_| {
                tracing::error!(
                    event = "application_failed",
                    component = "meeting",
                    "会议预约后台退出异常"
                );
            },
        );
        return;
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("--codeagent-service")) {
        let stopping =
            std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("--stop"));
        run_background(
            || {
                if stopping {
                    jchtools_codeagent::codeagent::stop()
                } else {
                    jchtools_codeagent::codeagent::serve()
                }
            },
            |_| {
                tracing::error!(
                    event = "application_failed",
                    component = "codeagent",
                    stage = "serve",
                    error_type = "service_failure",
                    exit_code = 1,
                    "CodeAgent 后台异常退出"
                );
            },
        );
        return;
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("--scheduled-tasks-service")) {
        run_background(
            || match std::env::args_os()
                .nth(2)
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
            {
                Some("--stop") => jchtools_scheduled_tasks::stop_service(),
                Some("--stop-if-idle") => {
                    let pid = std::env::args_os()
                        .nth(3)
                        .and_then(|value| value.to_str()?.parse::<u32>().ok())
                        .filter(|&pid| pid != 0)
                        .ok_or("缺少待维护的定时任务后台进程号")?;
                    jchtools_scheduled_tasks::stop_if_idle(pid)
                }
                _ => jchtools_scheduled_tasks::serve(),
            },
            |_| {
                tracing::error!(
                    event = "application_failed",
                    component = "scheduled_tasks",
                    stage = "serve",
                    error_type = "service_failure",
                    exit_code = 1,
                    "定时任务后台异常退出"
                );
            },
        );
        return;
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("--system-pressure-service")) {
        let stopping =
            std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("--stop"));
        run_background(
            || {
                if stopping {
                    jchtools_system_pressure::stop().map(|_| ())
                } else {
                    jchtools_system_pressure::serve()
                }
            },
            |error| {
                tracing::error!(
                    event = "application_failed",
                    component = "system_pressure",
                    stage = "serve",
                    error_type = "service_failure",
                    error = %error,
                    exit_code = 1,
                    "系统压力记录后台异常退出"
                );
            },
        );
        return;
    }
    #[cfg(feature = "test-hooks")]
    if mode.as_deref() == Some(std::ffi::OsStr::new("--xberg-broker")) {
        run_background(jchtools_xberg::xberg_runtime::serve, |_| {
            tracing::error!(
                event = "application_failed",
                component = "xberg_broker",
                stage = "serve",
                error_type = "broker_failure",
                exit_code = 1,
                "共享代理异常退出"
            );
        });
        return;
    }
    #[cfg(feature = "perf-tracing")]
    let gui_result = jchtools_gui::gui::run_with_startup_clock(startup_started);
    #[cfg(not(feature = "perf-tracing"))]
    let gui_result = jchtools_gui::gui::run();
    if let Err(error) = gui_result {
        let _ = rfd::MessageDialog::new()
            .set_title("秒启工具箱启动失败")
            .set_description(format!("{error:#}"))
            .set_level(rfd::MessageLevel::Error)
            .show();
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    /// 回归（2026-10-24）：bin 的测试骨架曾是 GUI 子系统（windows_subsystem 为
    /// crate 级属性），验收脚本用 PowerShell `&` 直调骨架时不等待、不接输出、
    /// 不设退出码，阶段日志缺失并中断验收。生产构建仍须是 GUI 子系统，测试
    /// 构建必须是控制台子系统，此处自检当前骨架自身的 PE Subsystem 字段。
    #[test]
    fn bin_test_harness_uses_console_subsystem() {
        let exe = std::env::current_exe().expect("取得当前测试骨架路径");
        let image = fs::read(&exe).expect("读取测试骨架 PE 镜像");
        let pe_offset =
            u32::from_le_bytes(image[0x3C..0x40].try_into().expect("DOS 头 e_lfanew 完整"))
                as usize;
        assert_eq!(&image[pe_offset..pe_offset + 4], b"PE\0\0", "PE 签名");
        let optional_header = pe_offset + 24;
        let magic = u16::from_le_bytes(
            image[optional_header..optional_header + 2]
                .try_into()
                .expect("可选头 magic 完整"),
        );
        assert!(
            magic == 0x10B || magic == 0x20B,
            "未知可选头格式：0x{magic:X}"
        );
        const SUBSYSTEM_CONSOLE: u16 = 3;
        let subsystem = u16::from_le_bytes(
            image[optional_header + 68..optional_header + 70]
                .try_into()
                .expect("Subsystem 字段完整"),
        );
        assert_eq!(
            subsystem, SUBSYSTEM_CONSOLE,
            "测试骨架必须是控制台子系统，否则验收驱动无法采集结果"
        );
    }
}
