#![cfg_attr(windows, windows_subsystem = "windows")]

//! 工具箱统一后台；托盘、后台模块与引擎控制共用宿主。

use jchtools_foundation::{logging, xberg_settings};
#[cfg(feature = "test-hooks")]
use jchtools_xberg::xberg_runtime;

fn main() {
    #[cfg(feature = "perf-tracing")]
    let entry_started = std::time::Instant::now();
    match std::env::args().nth(1).as_deref() {
        Some("--maintenance-stop") => {
            use jchtools_foundation::app_exit::ControlEndpoint;
            require_isolation();
            let _diagnostics = init_diagnostics();
            let result = ControlEndpoint::Background
                .request_with_timeout("maintenance", std::time::Duration::from_secs(40));
            logging::flush_before_exit();
            if result.is_err() {
                std::process::exit(1);
            }
        }
        Some("--capabilities") => {
            println!(
                "{{\"shared_xberg_protocol\":2,\"background_service_protocol\":1,\"test_hooks\":{}}}",
                cfg!(feature = "test-hooks")
            );
        }
        #[cfg(feature = "test-hooks")]
        Some("--xberg-broker") => {
            #[cfg(windows)]
            require_start_allowed();
            // P-10：代理进程落盘诊断日志（IPC 与引擎生命周期的关键证据）。
            let _flush_on_unwind = init_diagnostics();
            #[cfg(feature = "perf-tracing")]
            tracing::info!(
                target: "perf",
                event = "screenshot_worker_entry",
                mode = "broker",
                elapsed_ms = entry_started.elapsed().as_secs_f64() * 1000.0,
                "截图工作进程入口至日志初始化"
            );
            let served = xberg_runtime::serve();
            if served.is_err() {
                tracing::error!(
                    event = "application_failed",
                    stage = "serve",
                    error_type = "broker_failure",
                    exit_code = 1,
                    "截图共享代理异常退出"
                );
            }
            logging::flush_before_exit();
            if served.is_err() {
                std::process::exit(1);
            }
        }
        Some(flag @ ("--service" | "--service--autostart" | "--service--xberg")) => {
            require_isolation();
            jchtools_xberg::xberg_runtime::release_launcher_pipes();
            #[cfg(windows)]
            require_start_allowed();
            let autostart = flag == "--service--autostart";
            // P-10：初始化失败尝试用户级日志落点；均失败时 stderr 报告并继续服务。
            let _flush_on_unwind = init_diagnostics();
            #[cfg(feature = "perf-tracing")]
            tracing::info!(
                target: "perf",
                event = "screenshot_worker_entry",
                mode = "service",
                elapsed_ms = entry_started.elapsed().as_secs_f64() * 1000.0,
                "截图工作进程入口至日志初始化"
            );
            let served = jchtools_foundation::process_job::protect_child_tree().and_then(|()| {
                if flag == "--service--xberg" {
                    snap_ocr_worker::service::run_temporary()
                } else {
                    snap_ocr_worker::service::run_service(autostart)
                }
            });
            if let Err(error) = &served {
                tracing::error!(
                    event = "application_failed",
                    stage = "serve",
                    error_type = "service_failure",
                    exit_code = 1,
                    "截图服务异常退出"
                );
                eprintln!("截图服务启动失败：{error}");
            }
            logging::flush_before_exit();
            match served {
                Ok(Some(_guard)) => std::process::exit(0),
                Ok(None) => {}
                Err(_) => std::process::exit(1),
            }
        }
        _ => {
            eprintln!("请从秒启工具箱主界面启动截图服务");
            std::process::exit(2);
        }
    }
}

fn init_diagnostics() -> logging::FlushOnDrop {
    if let Some(guard) = xberg_settings::state_dir()
        .ok()
        .as_deref()
        .and_then(logging::init)
    {
        logging::hold_for_process(guard);
    }
    logging::FlushOnDrop
}

fn require_isolation() {
    for variable in [
        "JCHTOOLS_TEST_STATE_DIR",
        "JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT",
    ] {
        if std::env::var_os(variable).is_some_and(|path| {
            !cfg!(feature = "test-hooks") || !std::path::Path::new(&path).is_absolute()
        }) {
            // 隔离驱动启动错版本时不回退到真实配置、任务或注册表。
            // 2 保留给不认识维护命令的旧版；拒绝隔离失败时不得让安装器回退到强制停止。
            std::process::exit(64);
        }
    }
}

#[cfg(windows)]
fn require_start_allowed() {
    match jchtools_foundation::app_exit::exiting() {
        Ok(false) => {}
        Ok(true) => std::process::exit(0),
        Err(error) => {
            eprintln!("无法确认秒启工具箱是否正在退出：{error}");
            std::process::exit(1);
        }
    }
}
