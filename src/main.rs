// 单元测试使用控制台子系统，以便捕获输出和退出码。
#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]
//! JchTools 图形界面入口：全部界面组装在 `jchtools_gui::gui`（保持 bin 为薄壳，便于测试）。
use std::{ffi::OsString, process::ExitCode};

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
};

#[derive(Debug, PartialEq, Eq)]
enum Startup {
    Gui,
    Reject,
    Meeting,
    CodeAgent,
    ScheduledTasks,
    SystemPressure,
}

fn startup(mode: Option<&str>, action: Option<&str>, isolated: bool) -> Startup {
    let service = match mode {
        Some("--meeting-booking-service") => Startup::Meeting,
        Some("--codeagent-service") => Startup::CodeAgent,
        Some("--scheduled-tasks-service") => Startup::ScheduledTasks,
        Some("--system-pressure-service") => Startup::SystemPressure,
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
    let argument = args.next();
    let action = argument.as_deref().and_then(std::ffi::OsStr::to_str);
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

fn main() -> ExitCode {
    launch(
        std::env::args_os,
        &SYSTEM,
        open_gui,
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

    const OFFLINE: Services<()> = Services {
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
    };

    #[test]
    fn maintenance_returns_service_status_and_flushes_even_on_failure() {
        for (mode, action, pid, expected) in [
            ("--meeting-booking-service", "--stop", "", 0),
            ("--codeagent-service", "--stop", "", 0),
            ("--scheduled-tasks-service", "--stop", "", 0),
            ("--scheduled-tasks-service", "--stop-if-idle", "42", 0),
            ("--scheduled-tasks-service", "--stop-if-idle", "43", 1),
            ("--scheduled-tasks-service", "--stop-if-idle", "0", 1),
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
    fn idle_stop_requires_a_nonzero_windows_pid() {
        for value in [None, Some("0"), Some("-1"), Some("4294967296"), Some("12x")] {
            assert!(maintenance_pid(value).is_err());
        }
        assert_eq!(maintenance_pid(Some("4294967295")), Ok(u32::MAX));
    }
}
