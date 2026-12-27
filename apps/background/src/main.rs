#![cfg_attr(windows, windows_subsystem = "windows")]

//! 工具箱统一后台；托盘、后台模块与引擎控制共用宿主。

use jchtools_foundation::{
    app_exit,
    app_identity::{BACKGROUND_SERVICE_PROTOCOL, SHARED_XBERG_PROTOCOL},
    logging, process_job,
};
use jchtools_xberg::xberg_runtime;
use std::fmt;
use std::io::{self, Write};

fn main() {
    let mut host = ProcessHost::default();
    run_process(std::env::args(), &mut host, |code| {
        std::process::exit(code);
    });
    // 控制监听线程由进程拥有；成功结束后也不能先释放单实例句柄再退出。
    std::process::exit(0);
}

fn run_process(
    args: impl Iterator<Item = String>,
    host: &mut impl Host,
    terminate: impl FnOnce(i32),
) {
    match run_entry(args, host) {
        Outcome::Return => {}
        Outcome::Exit(code) => terminate(code),
        // 主进程协调退出期间保持退出门直到后台进程终止。
        Outcome::KeepGuard(_guard) => terminate(0),
    }
}

enum Outcome<G> {
    Return,
    Exit(i32),
    KeepGuard(G),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceMode {
    Resident { autostart: bool },
    Temporary,
}

enum Output {
    Stdout,
    Stderr,
}

impl Output {
    fn print(self, host: &mut impl Host, message: fmt::Arguments<'_>) {
        let (result, stream) = match self {
            Self::Stdout => (writeln!(host.stdout(), "{message}"), "stdout"),
            Self::Stderr => (writeln!(host.stderr(), "{message}"), "stderr"),
        };
        // 保留 println!/eprintln! 在输出不可用时的失败契约。
        result.unwrap_or_else(|error| panic!("failed printing to {stream}: {error}"));
    }
}

trait Host {
    type ExitGuard;
    type Diagnostics;

    fn has_env(&self, name: &str) -> bool;
    fn init_logging(&mut self) -> Self::Diagnostics;
    fn flush_logging(&mut self);
    fn maintenance_autostart(&mut self, args: impl Iterator<Item = String>) -> i32;
    fn release_launcher_pipes(&mut self);
    #[cfg(windows)]
    fn exiting(&mut self) -> Result<bool, String>;
    #[cfg(windows)]
    fn install_ready(&self) -> Result<(), String> { Ok(()) }
    fn serve_broker(&mut self) -> Result<(), String>;
    fn protect_child_tree(&mut self) -> Result<(), String>;
    fn serve_resident(&mut self, autostart: bool) -> Result<Option<Self::ExitGuard>, String>;
    fn serve_temporary(&mut self) -> Result<Option<Self::ExitGuard>, String>;
    fn stdout(&mut self) -> impl Write;
    fn stderr(&mut self) -> impl Write;
}

#[derive(Default)]
struct ProcessHost {
    instance: jchtools_background::service::ProcessInstance,
}

impl Host for ProcessHost {
    type ExitGuard = app_exit::ExitGuard;
    type Diagnostics = logging::FlushOnDrop;

    fn has_env(&self, name: &str) -> bool {
        std::env::var_os(name).is_some()
    }

    fn init_logging(&mut self) -> Self::Diagnostics {
        logging::init_for_process()
    }

    fn flush_logging(&mut self) {
        logging::flush_before_exit();
    }

    fn maintenance_autostart(&mut self, args: impl Iterator<Item = String>) -> i32 {
        jchtools_background::service::maintenance_autostart(args)
    }

    fn release_launcher_pipes(&mut self) {
        xberg_runtime::release_launcher_pipes();
    }

    #[cfg(windows)]
    fn exiting(&mut self) -> Result<bool, String> {
        app_exit::exiting()
    }

    #[cfg(windows)]
    fn install_ready(&self) -> Result<(), String> {
        app_exit::maintenance::require_install_ready()
    }

    fn serve_broker(&mut self) -> Result<(), String> {
        xberg_runtime::serve()
    }

    fn protect_child_tree(&mut self) -> Result<(), String> {
        process_job::protect_child_tree()
    }

    fn serve_resident(&mut self, autostart: bool) -> Result<Option<Self::ExitGuard>, String> {
        #[cfg(windows)]
        jchtools_foundation::app_paths::repair_cli();
        jchtools_background::service::run_service(autostart, &mut self.instance)
    }

    fn serve_temporary(&mut self) -> Result<Option<Self::ExitGuard>, String> {
        jchtools_background::service::run_temporary(&mut self.instance)
    }

    fn stdout(&mut self) -> impl Write {
        io::stdout().lock()
    }

    fn stderr(&mut self) -> impl Write {
        io::stderr().lock()
    }
}

fn run_entry<H: Host>(
    mut args: impl Iterator<Item = String>,
    host: &mut H,
) -> Outcome<H::ExitGuard> {
    #[cfg(feature = "perf-tracing")]
    let entry_started = std::time::Instant::now();
    let service_mode = match args.nth(1).as_deref() {
        Some("--maintenance-autostart") => {
            if requests_unsupported_isolation(host) {
                return Outcome::Exit(64);
            }
            let _diagnostics = host.init_logging();
            let code = host.maintenance_autostart(args);
            host.flush_logging();
            return Outcome::Exit(code);
        }
        Some("--capabilities") => {
            Output::Stdout.print(
                host,
                format_args!(
                    "{{\"shared_xberg_protocol\":{SHARED_XBERG_PROTOCOL},\"background_service_protocol\":{BACKGROUND_SERVICE_PROTOCOL},\"test_hooks\":false}}"
                ),
            );
            return Outcome::Return;
        }
        Some("--xberg-broker") => None,
        Some("--service") => Some(ServiceMode::Resident { autostart: false }),
        Some("--service--autostart") => Some(ServiceMode::Resident { autostart: true }),
        Some("--service--xberg") => Some(ServiceMode::Temporary),
        _ => {
            Output::Stderr.print(host, format_args!("请从秒启工具箱主界面启动后台"));
            return Outcome::Exit(2);
        }
    };
    if requests_unsupported_isolation(host) {
        return Outcome::Exit(64);
    }
    if service_mode.is_some() {
        host.release_launcher_pipes();
    }
    let _diagnostics = host.init_logging();
    let source = match service_mode {
        Some(ServiceMode::Resident { autostart: true }) => "login",
        Some(ServiceMode::Resident { autostart: false }) => "manual",
        Some(ServiceMode::Temporary) => "temporary_ocr",
        None => "broker",
    };
    tracing::info!(event = "background_entry", source, "工具箱后台启动");
    #[cfg(windows)]
    if let Some(code) = startup_denied(host) {
        host.flush_logging();
        return Outcome::Exit(code);
    }
    #[cfg(feature = "perf-tracing")]
    tracing::info!(
        target: "perf",
        event = "background_entry",
        source,
        elapsed_ms = entry_started.elapsed().as_secs_f64() * 1000.0,
        "工具箱后台入口至日志初始化"
    );
    match service_mode {
        Some(mode) => run_service(host, mode),
        None => {
            let served = host.serve_broker();
            if served.is_err() {
                tracing::error!(
                    event = "application_failed",
                    stage = "serve",
                    error_type = "broker_failure",
                    exit_code = 1,
                    "截图共享代理异常退出"
                );
            }
            host.flush_logging();
            if served.is_ok() {
                Outcome::Return
            } else {
                Outcome::Exit(1)
            }
        }
    }
}

fn requests_unsupported_isolation(host: &impl Host) -> bool {
    // 不接受隔离驱动参数，避免用错版本时访问真实配置、任务或注册表。
    // 2 保留给不认识维护命令的旧版；拒绝隔离失败时不得让安装器回退到强制停止。
    [
        "JCHTOOLS_TEST_STATE_DIR",
        "JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT",
    ]
    .into_iter()
    .any(|variable| host.has_env(variable))
}

#[cfg(windows)]
fn startup_denied(host: &mut impl Host) -> Option<i32> {
    if let Err(reason) = host.install_ready() {
        tracing::warn!(
            event = "background_launch_skipped",
            stage = "install_readiness",
            reason = %logging::safe_error(&reason),
            "安装尚未完成，未启动后台"
        );
        return Some(0);
    }
    match host.exiting() {
        Ok(false) => None,
        Ok(true) => {
            tracing::info!(
                event = "background_launch_skipped",
                stage = "exit_check",
                reason = "application_exiting",
                "应用正在退出，未启动后台"
            );
            Some(0)
        }
        Err(error) => {
            tracing::error!(event = "application_failed", stage = "exit_check", reason = %logging::safe_error(&error), exit_code = 1, "无法确认应用退出状态");
            Output::Stderr.print(
                host,
                format_args!("无法确认秒启工具箱是否正在退出：{error}"),
            );
            Some(1)
        }
    }
}

fn run_service<H: Host>(host: &mut H, mode: ServiceMode) -> Outcome<H::ExitGuard> {
    let mut stage = "protect_child_tree";
    let served = host.protect_child_tree().and_then(|()| match mode {
        ServiceMode::Resident { autostart } => {
            stage = "resident_service";
            host.serve_resident(autostart)
        }
        ServiceMode::Temporary => {
            stage = "temporary_service";
            host.serve_temporary()
        }
    });
    if let Err(error) = &served {
        tracing::error!(
            event = "application_failed",
            stage,
            error_type = "service_failure",
            exit_code = 1,
            "截图服务异常退出"
        );
        Output::Stderr.print(host, format_args!("截图服务启动失败：{error}"));
    }
    host.flush_logging();
    match served {
        Ok(Some(guard)) => Outcome::KeepGuard(guard),
        Ok(None) => Outcome::Return,
        Err(_) => Outcome::Exit(1),
    }
}

#[cfg(test)]
#[path = "service/protocol/test_events.rs"]
mod test_events;

#[cfg(test)]
mod tests {
    use super::test_events::capture;
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use tracing::Level;

    enum LaunchFailure {
        Broker,
        Protect,
        Service,
    }

    #[derive(Default)]
    struct MemoryHost {
        env: Option<&'static str>,
        #[cfg(windows)]
        exiting: Option<bool>,
        #[cfg(windows)]
        unfinished_install: bool,
        failure: Option<LaunchFailure>,
        guard_dropped: Option<Rc<Cell<bool>>>,
        launches: Vec<ServiceMode>,
        actions: Vec<&'static str>,
        maintenance_code: i32,
        maintenance_args: Vec<String>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    }

    struct ExitGate(Rc<Cell<bool>>);
    impl Drop for ExitGate {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    impl Host for MemoryHost {
        type ExitGuard = ExitGate;
        type Diagnostics = ();

        fn has_env(&self, name: &str) -> bool {
            self.env == Some(name)
        }

        fn init_logging(&mut self) {
            self.actions.push("logging");
        }

        fn flush_logging(&mut self) {
            self.actions.push("flush");
        }

        fn maintenance_autostart(&mut self, args: impl Iterator<Item = String>) -> i32 {
            self.actions.push("maintenance");
            self.maintenance_args = args.collect();
            self.maintenance_code
        }

        fn release_launcher_pipes(&mut self) {
            self.actions.push("detach");
        }

        #[cfg(windows)]
        fn exiting(&mut self) -> Result<bool, String> {
            self.actions.push("exiting");
            self.exiting.ok_or_else(|| "退出门无法打开".to_owned())
        }

        #[cfg(windows)]
        fn install_ready(&self) -> Result<(), String> {
            if self.unfinished_install { Err("安装替换尚未完成".into()) } else { Ok(()) }
        }

        fn serve_broker(&mut self) -> Result<(), String> {
            self.actions.push("broker");
            if matches!(self.failure, Some(LaunchFailure::Broker)) {
                return Err("代理退出".into());
            }
            Ok(())
        }

        fn protect_child_tree(&mut self) -> Result<(), String> {
            self.actions.push("protect");
            if matches!(self.failure, Some(LaunchFailure::Protect)) {
                return Err("子进程树无法保护".into());
            }
            Ok(())
        }

        fn serve_resident(&mut self, autostart: bool) -> Result<Option<Self::ExitGuard>, String> {
            self.serve(ServiceMode::Resident { autostart })
        }

        fn serve_temporary(&mut self) -> Result<Option<Self::ExitGuard>, String> {
            self.serve(ServiceMode::Temporary)
        }

        fn stdout(&mut self) -> impl Write {
            &mut self.stdout
        }

        fn stderr(&mut self) -> impl Write {
            &mut self.stderr
        }
    }

    impl MemoryHost {
        fn serve(&mut self, mode: ServiceMode) -> Result<Option<ExitGate>, String> {
            self.actions.push("service");
            self.launches.push(mode);
            if matches!(self.failure, Some(LaunchFailure::Service)) {
                return Err("服务无法启动".into());
            }
            Ok(self
                .guard_dropped
                .as_ref()
                .map(|gate| ExitGate(Rc::clone(gate))))
        }
    }

    fn allowed_host() -> MemoryHost {
        MemoryHost {
            #[cfg(windows)]
            exiting: Some(false),
            ..MemoryHost::default()
        }
    }

    fn launch(flag: Option<&str>, host: &mut MemoryHost) -> Outcome<ExitGate> {
        run_entry(
            std::iter::once(env!("CARGO_BIN_NAME"))
                .chain(flag)
                .map(str::to_owned),
            host,
        )
    }

    #[test]
    fn capabilities_and_unrecognized_flags_never_start_background_components() {
        let mut host = MemoryHost::default();
        assert!(matches!(
            launch(Some("--capabilities"), &mut host),
            Outcome::Return
        ));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&host.stdout).ok(),
            Some(serde_json::json!({
                "shared_xberg_protocol": 3,
                "background_service_protocol": 2,
                "test_hooks": false
            }))
        );
        assert!(host.stdout.ends_with(b"\n"), "能力探测必须返回完整的一行");
        assert!(host.stderr.is_empty());
        assert!(host.actions.is_empty());
        for flag in [None, Some("--service--unknown")] {
            let mut host = MemoryHost::default();
            assert!(matches!(launch(flag, &mut host), Outcome::Exit(2)));
            assert!(host.stdout.is_empty());
            assert!(String::from_utf8_lossy(&host.stderr).contains("从秒启工具箱主界面启动"));
            assert!(host.stderr.ends_with(b"\n"));
            assert!(host.actions.is_empty());
        }
    }

    #[test]
    fn maintenance_autostart_dispatches_with_logging_and_preserves_remaining_arguments() {
        let mut host = MemoryHost {
            maintenance_code: 7,
            ..MemoryHost::default()
        };
        let outcome = run_entry(
            ["JchTools", "--maintenance-autostart", "fresh", "root"]
                .into_iter()
                .map(str::to_owned),
            &mut host,
        );
        assert!(matches!(outcome, Outcome::Exit(7)));
        assert_eq!(host.actions, ["logging", "maintenance", "flush"]);
        assert_eq!(
            host.maintenance_args,
            vec!["fresh".to_owned(), "root".to_owned()]
        );
        assert!(host.stdout.is_empty());
        assert!(host.stderr.is_empty());

        let mut isolated = MemoryHost {
            env: Some("JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT"),
            maintenance_code: 7,
            ..MemoryHost::default()
        };
        assert!(matches!(
            launch(Some("--maintenance-autostart"), &mut isolated),
            Outcome::Exit(64)
        ));
        assert!(isolated.actions.is_empty());
        assert!(isolated.maintenance_args.is_empty());
    }

    #[test]
    fn process_host_rejects_incomplete_maintenance_request_without_side_effects() {
        let mut host = ProcessHost::default();
        assert_eq!(host.maintenance_autostart(std::iter::empty()), 2);
    }

    #[test]
    fn isolation_mismatch_has_distinct_exit_status_and_no_side_effects() {
        for env in [
            "JCHTOOLS_TEST_STATE_DIR",
            "JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT",
        ] {
            for flag in [
                "--xberg-broker",
                "--service",
                "--service--autostart",
                "--service--xberg",
            ] {
                let mut host = MemoryHost {
                    env: Some(env),
                    ..allowed_host()
                };
                assert!(matches!(launch(Some(flag), &mut host), Outcome::Exit(64)));
                assert!(host.actions.is_empty());
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn exit_gate_blocks_broker_and_service_before_starting_children() {
        for flag in ["--xberg-broker", "--service", "--service--xberg"] {
            let mut exiting = MemoryHost {
                exiting: Some(true),
                ..MemoryHost::default()
            };
            assert!(matches!(launch(Some(flag), &mut exiting), Outcome::Exit(0)));
            assert!(exiting.stderr.is_empty());
            let mut failed = MemoryHost::default();
            assert!(matches!(launch(Some(flag), &mut failed), Outcome::Exit(1)));
            assert!(String::from_utf8_lossy(&failed.stderr).contains("退出门无法打开"));
            for host in [&exiting, &failed] {
                assert!(host.actions.ends_with(&["logging", "exiting", "flush"]));
                assert!(!host
                    .actions
                    .iter()
                    .any(|action| matches!(*action, "broker" | "protect" | "service")));
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn incomplete_installation_skips_all_product_host_modes_silently() {
        for flag in ["--xberg-broker", "--service", "--service--autostart", "--service--xberg"] {
            let mut host = MemoryHost { unfinished_install: true, ..allowed_host() };
            assert!(matches!(launch(Some(flag), &mut host), Outcome::Exit(0)));
            assert!(host.stderr.is_empty());
            assert!(host.launches.is_empty());
            assert!(!host.actions.iter().any(|action| matches!(*action, "exiting" | "protect" | "broker" | "service")));
        }
    }

    #[test]
    fn service_modes_preserve_autostart_and_protect_the_child_tree() {
        for (flag, mode) in [
            ("--service", ServiceMode::Resident { autostart: false }),
            (
                "--service--autostart",
                ServiceMode::Resident { autostart: true },
            ),
            ("--service--xberg", ServiceMode::Temporary),
        ] {
            let mut host = allowed_host();
            assert!(matches!(launch(Some(flag), &mut host), Outcome::Return));
            assert_eq!(host.launches, [mode]);
            assert!(host.actions.ends_with(&["protect", "service", "flush"]));
            assert!(host.actions.starts_with(&["detach", "logging"]));
        }
        let mut host = MemoryHost {
            failure: Some(LaunchFailure::Protect),
            ..allowed_host()
        };
        assert!(matches!(
            launch(Some("--service--xberg"), &mut host),
            Outcome::Exit(1)
        ));
        assert!(host.launches.is_empty());
        assert!(String::from_utf8_lossy(&host.stderr).contains("子进程树无法保护"));
    }

    #[test]
    fn service_exit_keeps_gate_alive_and_reports_startup_errors() {
        let gate = Rc::new(Cell::new(false));
        let mut host = MemoryHost {
            guard_dropped: Some(Rc::clone(&gate)),
            ..allowed_host()
        };
        let exit_code = Cell::new(None);
        run_process(
            [env!("CARGO_BIN_NAME"), "--service"]
                .into_iter()
                .map(str::to_owned),
            &mut host,
            |code| {
                exit_code.set(Some(code));
                assert!(!gate.get(), "进程退出之前不能解除退出门");
            },
        );
        assert_eq!(exit_code.get(), Some(0));
        assert_eq!(host.actions.last(), Some(&"flush"));
        assert!(gate.get());

        let mut host = MemoryHost {
            failure: Some(LaunchFailure::Service),
            ..allowed_host()
        };
        assert!(matches!(
            launch(Some("--service"), &mut host),
            Outcome::Exit(1)
        ));
        assert!(String::from_utf8_lossy(&host.stderr).contains("服务无法启动"));
        assert_eq!(host.actions.last(), Some(&"flush"));
    }

    #[test]
    fn startup_diagnostics_identify_the_failed_stage_without_exposing_error_details() {
        for (flag, failure, stage) in [
            (
                "--service--autostart",
                LaunchFailure::Protect,
                "protect_child_tree",
            ),
            ("--service", LaunchFailure::Service, "resident_service"),
            (
                "--service--xberg",
                LaunchFailure::Service,
                "temporary_service",
            ),
            ("--xberg-broker", LaunchFailure::Broker, "serve"),
        ] {
            let mut host = MemoryHost {
                failure: Some(failure),
                ..allowed_host()
            };
            let status = Cell::new(None);
            let ((), events) = capture(|| {
                run_process(
                    [env!("CARGO_BIN_NAME"), flag].into_iter().map(str::to_owned),
                    &mut host,
                    |code| status.set(Some(code)),
                )
            });
            assert_eq!(status.get(), Some(1));
            let failure = events
                .iter()
                .find(|event| event.field("event") == Some("application_failed"));
            assert!(
                failure.is_some_and(|failure| failure.level() == Level::ERROR
                    && failure.field("stage") == Some(stage)
                    && !failure.contains("服务无法启动"))
            );
        }
        run_process(
            [env!("CARGO_BIN_NAME"), "--xberg-broker"]
                .into_iter()
                .map(str::to_owned),
            &mut allowed_host(),
            |_| panic!("正常退出的代理不需要强制终止"),
        );
    }

    #[test]
    fn broker_failure_exits_nonzero_without_starting_service() {
        for failure in [None, Some(LaunchFailure::Broker)] {
            let succeeds = failure.is_none();
            let mut host = MemoryHost {
                failure,
                ..allowed_host()
            };
            let outcome = launch(Some("--xberg-broker"), &mut host);
            assert!(if succeeds {
                matches!(outcome, Outcome::Return)
            } else {
                matches!(outcome, Outcome::Exit(1))
            });
            assert!(host.actions.ends_with(&["broker", "flush"]));
            assert!(host.launches.is_empty());
            assert!(!host.actions.contains(&"protect"));
        }
    }
}
