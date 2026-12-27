// 单元测试使用控制台子系统，以便捕获输出和退出码。
#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]
//! JchTools 图形界面入口：全部界面组装在 `jchtools_gui::gui`（保持 bin 为薄壳，便于测试）。
use std::{ffi::OsString, process::ExitCode};

#[cfg(windows)]
mod deployment;
#[cfg(windows)]
mod transaction_policy;

type ServiceResult = Result<(), String>;

struct Services<G> {
    state_dir: fn() -> Option<OsString>,
    init: fn() -> G,
    flush: fn(),
    meeting: fn(Option<&str>) -> ServiceResult,
    stop_agent: fn() -> ServiceResult,
    stop_tasks: fn() -> ServiceResult,
    stop_idle: fn(u32) -> ServiceResult,
    stop_pressure: fn() -> ServiceResult,
    maintenance: fn(&mut dyn Iterator<Item = OsString>) -> ServiceResult,
}

const SYSTEM: Services<jchtools_foundation::logging::FlushOnDrop> = Services {
    state_dir: || std::env::var_os("JCHTOOLS_TEST_STATE_DIR"),
    init: jchtools_foundation::logging::init_for_process,
    flush: jchtools_foundation::logging::flush_before_exit,
    meeting: jchtools_meeting_booking::service,
    stop_agent: jchtools_codeagent::codeagent::stop,
    stop_tasks: jchtools_scheduled_tasks::stop_service,
    stop_idle: jchtools_scheduled_tasks::stop_if_idle,
    stop_pressure: || jchtools_system_pressure::stop().map(|_| ()),
    maintenance: run_maintenance,
};

#[derive(Debug, PartialEq, Eq)]
enum Startup {
    Gui,
    Reject,
    Meeting,
    CodeAgent,
    ScheduledTasks,
    SystemPressure,
    Maintenance,
}

fn run_maintenance(args: &mut dyn Iterator<Item = OsString>) -> ServiceResult {
    #[cfg(windows)]
    return jchtools_foundation::app_exit::maintenance::run_installer_helper(
        args, jchtools_xberg::xberg_runtime::stop_idle_for_maintenance,
    );
    #[cfg(not(windows))]
    {
        let _ = args;
        Err("当前平台不支持安装器维护".into())
    }
}

fn startup(mode: Option<&str>, action: Option<&str>, isolated: bool) -> Startup {
    let service = match mode {
        Some("--meeting-booking-service") => Startup::Meeting,
        Some("--codeagent-service") => Startup::CodeAgent,
        Some("--scheduled-tasks-service") => Startup::ScheduledTasks,
        Some("--system-pressure-service") => Startup::SystemPressure,
        Some("--maintenance-stop") => return if isolated { Startup::Reject } else { Startup::Maintenance },
        Some("--xberg-broker") => return Startup::Reject,
        _ => return Startup::Gui,
    };
    // 安装器仍可向旧版本发维护停止命令，但不允许独立启动后台或误用真实账户。
    let supported = action == Some("--stop")
        || (service == Startup::ScheduledTasks && action == Some("--stop-if-idle"));
    if !supported
        || (isolated
            && matches!(
                service,
                Startup::Meeting | Startup::CodeAgent | Startup::ScheduledTasks
            ))
    {
        return Startup::Reject;
    }
    service
}

fn maintenance_pid(value: Option<&str>) -> Result<u32, &'static str> {
    value
        .and_then(|value| value.parse().ok())
        .filter(|&pid| pid != 0)
        .ok_or("缺少待维护的定时任务后台进程号")
}

fn run<G, E: std::fmt::Display>(
    mut args: impl Iterator<Item = OsString>,
    isolated: bool,
    services: &Services<G>,
    gui: impl FnOnce() -> Result<(), E>,
    show_error: impl FnOnce(rfd::MessageDialog),
) -> ExitCode {
    let mode = args.next();
    #[cfg(windows)]
    if let Some(command @ ("--installer-deploy" | "--installer-cli")) =
        mode.as_deref().and_then(std::ffi::OsStr::to_str)
    {
        if isolated {
            return ExitCode::SUCCESS;
        }
        let _flush = (services.init)();
        let code = if command == "--installer-deploy" {
            deployment::deploy(args)
        } else {
            jchtools_foundation::app_paths::repair_cli();
            0
        };
        (services.flush)();
        return ExitCode::from(code);
    }
    let argument = args.next();
    let action = argument.as_deref().and_then(std::ffi::OsStr::to_str);
    #[cfg(windows)]
    if mode.as_deref().is_some_and(|mode| mode == "--installer-transaction") {
        let suffix = args.next();
        return match (isolated, argument, suffix, args.next()) {
            (false, Some(path), Some(suffix), None) => suffix.to_str().map_or(
                ExitCode::FAILURE,
                |suffix| ExitCode::from(transaction_policy::decide(std::path::Path::new(&path), suffix)),
            ),
            _ => ExitCode::FAILURE,
        };
    }
    #[cfg(windows)]
    if mode.as_deref().is_some_and(|mode| mode == "--installer-legacy-cli") {
        let app_id = args.next();
        let cli = args.next();
        let installed = args.next();
        return match (isolated, argument, app_id, cli, installed, args.next()) {
            (false, Some(ledger), Some(app_id), Some(cli), Some(directory), None) => app_id.to_str().map_or(
                ExitCode::FAILURE,
                |app_id| ExitCode::from(transaction_policy::legacy_cli(
                    std::path::Path::new(&ledger), app_id, std::path::Path::new(&cli),
                    std::path::Path::new(&directory),
                )),
            ),
            _ => ExitCode::FAILURE,
        };
    }
    #[cfg(windows)]
    if mode.as_deref().is_some_and(|mode| mode == "--installer-cli-owner") {
        let actual = args.next();
        let registered = args.next();
        return match (isolated, argument, actual, registered, args.next()) {
            (false, Some(dir), Some(actual), Some(registered), None) => {
                if actual.to_str().zip(registered.to_str()).is_some_and(|(actual, registered)| {
                    jchtools_foundation::app_paths::pending_cli_owns(
                        std::path::Path::new(&dir), actual, registered,
                    )
                }) {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            _ => ExitCode::FAILURE,
        };
    }
    let service = startup(
        mode.as_deref().and_then(std::ffi::OsStr::to_str),
        action,
        isolated,
    );
    match service {
        Startup::Reject => return ExitCode::from(2),
        Startup::Gui => {
            if let Err(error) = gui() {
                show_error(
                    rfd::MessageDialog::new()
                        .set_title("秒启工具箱启动失败")
                        .set_description(format!("{error:#}"))
                        .set_level(rfd::MessageLevel::Error),
                );
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    // 看门狗可直接退出进程；正常返回时也必须在错误上报后显式刷盘。
    let _flush_on_unwind = (services.init)();
    let stopping = action == Some("--stop");
    let result = match service {
        Startup::Meeting => (services.meeting)(action),
        Startup::CodeAgent => (services.stop_agent)(),
        Startup::ScheduledTasks if stopping => (services.stop_tasks)(),
        Startup::ScheduledTasks => {
            let pid = args.next();
            maintenance_pid(pid.as_deref().and_then(std::ffi::OsStr::to_str))
                .map_err(String::from)
                .and_then(services.stop_idle)
        }
        Startup::SystemPressure => (services.stop_pressure)(),
        Startup::Maintenance => (services.maintenance)(&mut argument.into_iter().chain(args)),
        Startup::Gui | Startup::Reject => unreachable!(),
    };
    let code = match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            match service {
                Startup::Meeting => tracing::error!(
                    event = "application_failed",
                    component = "meeting",
                    "会议预约后台退出异常"
                ),
                Startup::CodeAgent => tracing::error!(
                    event = "application_failed",
                    component = "codeagent",
                    stage = "serve",
                    error_type = "service_failure",
                    exit_code = 1,
                    "CodeAgent 后台异常退出"
                ),
                Startup::ScheduledTasks => tracing::error!(
                    event = "application_failed",
                    component = "scheduled_tasks",
                    stage = "serve",
                    error_type = "service_failure",
                    exit_code = 1,
                    "定时任务后台异常退出"
                ),
                Startup::SystemPressure => tracing::error!(
                    event = "application_failed",
                    component = "system_pressure",
                    stage = "serve",
                    error_type = "service_failure",
                    error = %error,
                    exit_code = 1,
                    "系统压力记录后台异常退出"
                ),
                Startup::Maintenance => tracing::warn!(
                    event = "installer_maintenance_failed",
                    reason = %jchtools_foundation::logging::safe_error(&error),
                ),
                Startup::Gui | Startup::Reject => unreachable!(),
            }
            ExitCode::FAILURE
        }
    };
    (services.flush)();
    code
}

#[cfg(not(feature = "perf-tracing"))]
use jchtools_gui::gui::run as open_gui;
#[cfg(feature = "perf-tracing")]
use jchtools_gui::gui::run_with_startup_clock as open_gui;

fn launch<G, E: std::fmt::Display, I: Iterator<Item = OsString>, R>(
    arguments: impl FnOnce() -> I,
    services: &Services<G>,
    #[cfg(feature = "perf-tracing")] gui: impl FnOnce(std::time::Instant) -> Result<(), E>,
    #[cfg(not(feature = "perf-tracing"))] gui: impl FnOnce() -> Result<(), E>,
    show: impl FnOnce(rfd::MessageDialog) -> R,
) -> ExitCode {
    #[cfg(feature = "perf-tracing")]
    let started = std::time::Instant::now();
    run(
        arguments().skip(1),
        (services.state_dir)().is_some(),
        services,
        #[cfg(feature = "perf-tracing")]
        || gui(started),
        #[cfg(not(feature = "perf-tracing"))]
        gui,
        |dialog| {
            show(dialog);
        },
    )
}

fn open_product_gui<E>(open: impl FnOnce() -> Result<(), E>) -> std::io::Result<()>
where
    E: std::fmt::Display,
{
    open().map_err(|error| std::io::Error::other(error.to_string()))
}

fn main() -> ExitCode {
    launch(
        std::env::args_os,
        &SYSTEM,
        #[cfg(not(feature = "perf-tracing"))]
        || open_product_gui(open_gui),
        #[cfg(feature = "perf-tracing")]
        |started| open_product_gui(|| open_gui(started)),
        rfd::MessageDialog::show,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static DIAGNOSTICS: Cell<&'static str> = const { Cell::new("未启动") };
    }

    pub(super) const OFFLINE: Services<()> = Services {
        state_dir: || None,
        init: || assert_eq!(DIAGNOSTICS.replace("记录中"), "未启动"),
        flush: || assert_eq!(DIAGNOSTICS.replace("已刷盘"), "记录中"),
        meeting: |action| match action {
            Some("--stop") => Ok(()),
            _ => Err("会议服务忙".into()),
        },
        stop_agent: || Ok(()),
        stop_tasks: || Ok(()),
        stop_idle: |pid| {
            if pid == 42 {
                Ok(())
            } else {
                Err("后台进程已变更".into())
            }
        },
        stop_pressure: || Err("停止超时".into()),
        maintenance: |args| {
            let values: Vec<_> = args.collect();
            if values.iter().map(|value| value.to_str())
                .eq(["root", "program", "-", "42", "attempt"].into_iter().map(Some)) {
                Ok(())
            } else {
                Err("安装器参数丢失".into())
            }
        },
    };

    #[test]
    fn installer_helper_preserves_all_positions_and_never_opens_the_gui() {
        let input = ["--maintenance-stop", "root", "program", "-", "42", "attempt"];
        let invoke = |isolated| run(
            input.into_iter().map(OsString::from), isolated, &OFFLINE,
            || -> Result<(), &'static str> { panic!("不应打开界面") },
            |_| panic!("不应创建对话框"),
        );
        DIAGNOSTICS.with(|diagnostics| diagnostics.set("未启动"));
        assert_eq!(invoke(true), ExitCode::from(2));
        DIAGNOSTICS.with(|diagnostics| assert_eq!(diagnostics.get(), "未启动"));
        assert_eq!(invoke(false), ExitCode::SUCCESS);
        DIAGNOSTICS.with(|diagnostics| assert_eq!(diagnostics.get(), "已刷盘"));
    }

    #[test]
    fn failed_installer_handoff_is_not_an_accepted_installation() {
        let busy = Services {
            maintenance: |_| Err("共享推理任务尚未到达终态".into()),
            ..OFFLINE
        };
        let code = run(
            ["--maintenance-stop", "root", "program", "-", "42", "attempt"]
                .into_iter()
                .map(OsString::from),
            false,
            &busy,
            || -> ServiceResult { panic!("安装预检失败不应打开窗口") },
            |_| panic!("安装预检失败不应新开对话框"),
        );
        assert_eq!(code, ExitCode::FAILURE);
        assert_eq!(DIAGNOSTICS.replace("未启动"), "已刷盘");
    }

    #[test]
    fn opening_the_product_gui_no_longer_consults_installation_readiness() {
        let opened = run(
            std::iter::empty(),
            false,
            &OFFLINE,
            || open_product_gui(|| -> ServiceResult { Ok(()) }),
            |_| panic!("正常启动不应弹窗"),
        );
        assert_eq!(opened, ExitCode::SUCCESS);

        let error = open_product_gui(|| Err("当前窗口启动失败"));
        assert_eq!(
            error.err().map(|error| error.to_string()).as_deref(),
            Some("当前窗口启动失败"),
        );
    }

    #[cfg(windows)]
    #[test]
    fn installer_recovery_requires_exact_arguments_and_reports_observed_state() -> std::io::Result<()> {
        use std::os::windows::ffi::OsStringExt;
        let temp = tempfile::tempdir()?;
        let path = temp.path().as_os_str().to_owned();
        std::fs::write(temp.path().join("staging"), b"version")?;
        std::fs::write(temp.path().join("unfinished"), b"version")?;
        std::fs::write(temp.path().join("inventory"), b"original programs and entries")?;
        let command = OsString::from("--installer-transaction");
        let version = OsString::from("version");
        let invoke = |args: Vec<OsString>, isolated| {
            run(
                args.into_iter(),
                isolated,
                &OFFLINE,
                || -> ServiceResult { panic!("读取安装回退状态不应打开窗口") },
                |_| panic!("安装器根据退出码获取回退状态"),
            )
        };
        assert_eq!(invoke(vec![command.clone(), path.clone(), version.clone()], false), ExitCode::from(11));
        std::fs::write(temp.path().join("committed"), b"version")?;
        assert_eq!(invoke(vec![command.clone(), path.clone(), version.clone()], false), ExitCode::from(10));
        assert_eq!(invoke(vec![command.clone(), path.clone(), version.clone()], true), ExitCode::FAILURE);
        assert_eq!(invoke(vec![command.clone(), path.clone(), version, "unexpected".into()], false), ExitCode::FAILURE);
        assert_eq!(invoke(vec![command.clone(), path.clone()], false), ExitCode::FAILURE);
        assert_eq!(
            invoke(vec![command, path, OsString::from_wide(&[0xd800])], false),
            ExitCode::FAILURE,
        );
        Ok(())
    }

    #[test]
    fn maintenance_returns_service_status_and_flushes_even_on_failure() {
        for (mode, action, pid, expected) in [
            ("--meeting-booking-service", "--stop", "", 0),
            ("--codeagent-service", "--stop", "", 0),
            ("--scheduled-tasks-service", "--stop", "", 0),
            ("--scheduled-tasks-service", "--stop-if-idle", "42", 0),
            ("--scheduled-tasks-service", "--stop-if-idle", "43", 1),
            ("--system-pressure-service", "--stop", "", 1),
        ] {
            let code = run(
                [mode, action, pid].into_iter().map(OsString::from),
                false,
                &OFFLINE,
                || -> ServiceResult { panic!("后台维护不应启动界面") },
                |_| panic!("后台维护不应弹窗"),
            );
            assert_eq!(code, ExitCode::from(expected), "{mode} {action} {pid}");
            assert_eq!(DIAGNOSTICS.replace("未启动"), "已刷盘");
        }
    }

    #[test]
    fn idle_stop_cannot_launch_an_unrelated_background_service() {
        for mode in [
            "--codeagent-service",
            "--system-pressure-service",
            "--meeting-booking-service",
            "--xberg-broker",
        ] {
            let code = run(
                [mode, "--stop-if-idle", "42"]
                    .into_iter()
                    .map(OsString::from),
                false,
                &OFFLINE,
                || -> ServiceResult { panic!("维护请求不应打开窗口") },
                |_| panic!("维护请求不应弹窗"),
            );
            assert_eq!(code, ExitCode::from(2), "{mode}");
            assert_eq!(DIAGNOSTICS.get(), "未启动");
        }
    }

    #[test]
    fn failed_stop_reports_failure_without_opening_the_gui() {
        let busy = Services {
            meeting: |_| Err("预约仍在提交".into()),
            stop_agent: || Err("等待退出超时".into()),
            ..OFFLINE
        };
        for mode in ["--meeting-booking-service", "--codeagent-service"] {
            let code = run(
                [mode, "--stop"].into_iter().map(OsString::from),
                false,
                &busy,
                || -> ServiceResult { panic!("停止失败不应启动窗口") },
                |_| panic!("停止失败不应弹窗"),
            );
            assert_eq!(code, ExitCode::FAILURE);
            assert_eq!(DIAGNOSTICS.replace("未启动"), "已刷盘");
        }
    }

    #[test]
    fn rejected_maintenance_has_no_service_or_window_side_effects() {
        let isolated = Services {
            state_dir: || Some(OsString::new()),
            ..OFFLINE
        };
        let code = launch(
            || {
                ["tool.exe", "--meeting-booking-service", "--stop"]
                    .into_iter()
                    .map(OsString::from)
            },
            &isolated,
            #[cfg(feature = "perf-tracing")]
            |_| -> ServiceResult { panic!("拒绝启动后不应打开窗口") },
            #[cfg(not(feature = "perf-tracing"))]
            || -> ServiceResult { panic!("拒绝启动后不应打开窗口") },
            |_| panic!("拒绝启动后不应弹窗"),
        );
        assert_eq!(code, ExitCode::from(2));
        assert_eq!(DIAGNOSTICS.get(), "未启动");
    }

    #[test]
    fn executable_name_is_not_a_maintenance_request() {
        let mut dialogs = 0;
        let code = launch(
            || {
                ["--codeagent-service", "--stop"]
                    .into_iter()
                    .map(OsString::from)
            },
            &OFFLINE,
            #[cfg(feature = "perf-tracing")]
            |_| Err("创建窗口失败"),
            #[cfg(not(feature = "perf-tracing"))]
            || Err("创建窗口失败"),
            |_| dialogs += 1,
        );
        assert_eq!(code, ExitCode::FAILURE);
        assert_eq!(dialogs, 1);
        assert_eq!(DIAGNOSTICS.get(), "未启动");
    }

    #[test]
    fn only_gui_failure_requires_a_dialog() {
        for result in [Ok(()), Err("创建窗口失败")] {
            let mut shown = false;
            let code = run(
                std::iter::empty(),
                false,
                &OFFLINE,
                || result,
                |_| shown = true,
            );
            assert_eq!(shown, result.is_err());
            assert_eq!(
                code,
                if shown {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                }
            );
            assert_eq!(DIAGNOSTICS.get(), "未启动");
        }
    }

    #[test]
    fn maintenance_only_accepts_explicit_stop_requests() {
        for (mode, expected) in [
            ("--meeting-booking-service", Startup::Meeting),
            ("--codeagent-service", Startup::CodeAgent),
            ("--scheduled-tasks-service", Startup::ScheduledTasks),
            ("--system-pressure-service", Startup::SystemPressure),
        ] {
            for action in [None, Some("--start"), Some("--stop-now")] {
                assert_eq!(startup(Some(mode), action, false), Startup::Reject);
            }
            assert_eq!(startup(Some(mode), Some("--stop"), false), expected);
        }
        assert_eq!(startup(None, None, false), Startup::Gui);
        assert_eq!(startup(Some("notes.txt"), None, false), Startup::Gui);
    }

    #[test]
    fn obsolete_broker_commands_cannot_open_the_foreground_window() {
        for action in [None, Some("--stop"), Some("--stop-if-idle")] {
            assert_eq!(
                startup(Some("--xberg-broker"), action, false),
                Startup::Reject
            );
        }
    }

    #[test]
    fn isolated_maintenance_cannot_reach_the_user_account() {
        for mode in [
            "--meeting-booking-service",
            "--codeagent-service",
            "--scheduled-tasks-service",
        ] {
            assert_eq!(startup(Some(mode), Some("--stop"), true), Startup::Reject);
        }
    }

    #[test]
    fn idle_stop_rejects_invalid_pids_before_contacting_the_service() {
        thread_local! {
            static REQUESTED_PID: Cell<Option<u32>> = const { Cell::new(None) };
        }

        let services = Services {
            stop_idle: |pid| {
                REQUESTED_PID.set(Some(pid));
                Ok(())
            },
            ..OFFLINE
        };
        let invoke = |pid: Option<&str>| {
            run(
                ["--scheduled-tasks-service", "--stop-if-idle"]
                    .into_iter()
                    .chain(pid)
                    .map(OsString::from),
                false,
                &services,
                || -> ServiceResult { panic!("维护请求不应打开窗口") },
                |_| panic!("维护请求不应弹窗"),
            )
        };

        for value in [None, Some("0"), Some("-1"), Some("4294967296"), Some("12x")] {
            let code = invoke(value);
            assert_eq!(REQUESTED_PID.take(), None, "{value:?}");
            assert_eq!(code, ExitCode::FAILURE, "{value:?}");
            assert_eq!(DIAGNOSTICS.replace("未启动"), "已刷盘");
        }

        assert_eq!(invoke(Some("4294967295")), ExitCode::SUCCESS);
        assert_eq!(REQUESTED_PID.take(), Some(u32::MAX));
        assert_eq!(DIAGNOSTICS.replace("未启动"), "已刷盘");
    }
}
