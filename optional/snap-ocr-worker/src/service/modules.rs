//! 通用后台：接收原启动入口发来的模块激活请求。模块保留各自的业务互斥和停止规则。
use jchtools_cross_clipboard::{ReceiveStatus, Receiver, Settings};
use jchtools_foundation::app_exit::{self, ControlEndpoint};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::Duration;

pub(super) const TEMPORARY: u8 = 0;
pub(super) const MANUAL: u8 = 1;
pub(super) const AUTOSTART: u8 = 2;
pub(super) const RETIRING: u8 = 3;

pub(super) type Maintenance = Arc<Mutex<Option<mpsc::Sender<super::Command>>>>;

pub(super) fn listen(mode: Arc<AtomicU8>, maintenance: Maintenance) -> Result<(), String> {
    let listener = ControlEndpoint::Background
        .claim()?
        .ok_or("统一后台控制已由其他进程占用")?;
    app_exit::host_modules();
    let mut modules = Modules::new(Workers {
        context: (),
        scheduled: |_| jchtools_scheduled_tasks::serve(),
        pressure: |_| jchtools_system_pressure::serve(),
        codeagent: |_| jchtools_codeagent::codeagent::serve(),
        meeting: |_, task| jchtools_meeting_booking::service(Some(task)),
    });
    listener.start(move |request| {
        dispatch(
            &mode,
            &maintenance,
            &request,
            || Ok(app_exit::paused() || app_exit::exiting()?),
            &mut modules,
        )
    })
}

#[derive(Clone)]
struct Workers<C> {
    context: C,
    scheduled: fn(&C) -> Result<(), String>,
    pressure: fn(&C) -> Result<(), String>,
    codeagent: fn(&C) -> Result<(), String>,
    meeting: fn(&C, &str) -> Result<(), String>,
}

impl<C> Workers<C> {
    fn run(&self, role: Role, argument: &str) -> Result<(), String> {
        match role {
            Role::Scheduled => (self.scheduled)(&self.context),
            Role::Pressure => (self.pressure)(&self.context),
            Role::Codeagent => (self.codeagent)(&self.context),
            Role::Meeting => (self.meeting)(&self.context, argument),
        }
    }
}

struct Modules<C> {
    workers: Workers<C>,
    clipboard: Option<Receiver>,
    welink: Option<jchtools_welink_forwarding::Controller>,
    red_clipboard: Option<jchtools_red_zone_clipboard::Controller>,
}

impl<C> Modules<C> {
    fn new(workers: Workers<C>) -> Self {
        Self {
            workers,
            clipboard: None,
            welink: None,
            red_clipboard: None,
        }
    }
}

fn dispatch(
    mode: &AtomicU8,
    maintenance: &Maintenance,
    request: &str,
    shutting_down: impl FnOnce() -> Result<bool, String>,
    modules: &mut Modules<impl Clone + Send + 'static>,
) -> Result<String, String> {
    match route(mode, request, shutting_down)? {
        Route::Maintenance => request_maintenance(maintenance, Duration::from_secs(35)),
        Route::Promoted => Ok(String::new()),
        Route::Clipboard(action) => clipboard_command(&mut modules.clipboard, action),
        Route::Welink(action) => modules
            .welink
            .get_or_insert_with(jchtools_welink_forwarding::Controller::default)
            .command(action),
        Route::RedClipboard(action) => modules
            .red_clipboard
            .get_or_insert_with(jchtools_red_zone_clipboard::Controller::default)
            .command(action),
        Route::Service(role, arg) => {
            let workers = modules.workers.clone();
            launch_module(role, arg, move |arg| workers.run(role, arg)).map(|_| String::new())
        }
    }
}

fn launch_module(
    role: Role,
    argument: &str,
    worker: impl FnOnce(&str) -> Result<(), String> + Send + 'static,
) -> Result<std::thread::JoinHandle<()>, String> {
    // 各模块的业务租约决定是否启动；上一个任务刚放锁仍在发通知时，不能吞掉新任务。
    let argument = argument.to_owned();
    let role = role.name();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let span = tracing::Span::current();
    std::thread::Builder::new()
        .name(role.into())
        .spawn(move || {
            tracing::dispatcher::with_default(&dispatch, || {
                let _entered = span.enter();
                if let Err(error) = worker(&argument) {
                    tracing::error!(module = role, %error, "统一后台模块停止异常");
                }
            });
        })
        .map_err(|error| format!("无法启动后台模块：{error}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Scheduled,
    Pressure,
    Codeagent,
    Meeting,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled-tasks",
            Self::Pressure => "system-pressure",
            Self::Codeagent => "codeagent",
            Self::Meeting => "meeting",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Route<'a> {
    Maintenance,
    Promoted,
    Clipboard(&'a str),
    Welink(&'a str),
    RedClipboard(&'a str),
    Service(Role, &'a str),
}

fn route<'a>(
    mode: &AtomicU8,
    request: &'a str,
    shutting_down: impl FnOnce() -> Result<bool, String>,
) -> Result<Route<'a>, String> {
    if request == "maintenance" {
        return Ok(Route::Maintenance);
    }
    if shutting_down()? {
        return Err("秒启工具箱正在退出".into());
    }
    let next = match request {
        "login" => Some(AUTOSTART),
        "resident" => Some(MANUAL),
        _ => None,
    };
    if let Some(next) = next {
        return match mode.compare_exchange(TEMPORARY, next, Ordering::AcqRel, Ordering::Acquire) {
            Err(RETIRING) => Err("临时推理后台正在退出，请稍后重试".into()),
            _ => Ok(Route::Promoted),
        };
    }
    if matches!(mode.load(Ordering::Acquire), TEMPORARY | RETIRING) {
        return Err("当前后台仅为独立命令行提供推理".into());
    }
    let (module, argument) = request.split_once(':').unwrap_or((request, ""));
    Ok(match (module, argument.is_empty()) {
        ("clipboard", _) => Route::Clipboard(argument),
        ("welink-forwarding", _) => Route::Welink(argument),
        ("red-zone-clipboard", _) => Route::RedClipboard(argument),
        ("scheduled-tasks", true) => Route::Service(Role::Scheduled, argument),
        ("system-pressure", true) => Route::Service(Role::Pressure, argument),
        ("codeagent", true) => Route::Service(Role::Codeagent, argument),
        ("meeting", false) if argument.len() == 36 => Route::Service(Role::Meeting, argument),
        _ => return Err("不支持此后台模块请求".into()),
    })
}

fn request_maintenance(maintenance: &Maintenance, timeout: Duration) -> Result<String, String> {
    let sender = maintenance
        .lock()
        .map_err(|_| "后台维护入口状态异常")?
        .clone()
        .ok_or("独立 OCR 正在运行，请稍后维护")?;
    let (reply, waiting) = mpsc::sync_channel(1);
    sender
        .send(super::Command::Maintenance(reply))
        .map_err(|_| "后台正在退出")?;
    waiting
        .recv_timeout(timeout)
        .map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => "等待后台维护答复超时",
            mpsc::RecvTimeoutError::Disconnected => "后台维护回执通道已关闭",
        })?
        .map(|()| String::new())
}

pub(super) fn clipboard_command(
    clipboard: &mut Option<Receiver>,
    action: &str,
) -> Result<String, String> {
    clipboard_command_with(clipboard, action, || {
        activate_clipboard(
            &jchtools_foundation::xberg_settings::state_dir()?,
            Receiver::start,
        )
    })
}

fn activate_clipboard<R>(
    root: &std::path::Path,
    start: impl FnOnce(std::path::PathBuf) -> Result<R, String>,
) -> Result<Option<R>, String> {
    let path = root.join("cross-clipboard.json");
    if Settings::load(&path)?.repository.is_empty() {
        Ok(None)
    } else {
        start(path).map(Some)
    }
}

trait ClipboardReceiver {
    fn reload(&mut self) -> Result<(), String>;
    fn status(&self) -> ReceiveStatus;
    fn log(&self, id: u64) -> Option<jchtools_cross_clipboard::ReceiveLog>;
    fn copy(&self, id: u64) -> Result<(), String>;
}

impl ClipboardReceiver for Receiver {
    fn reload(&mut self) -> Result<(), String> {
        Receiver::reload(self)
    }

    fn status(&self) -> ReceiveStatus {
        Receiver::status(self)
    }

    fn log(&self, id: u64) -> Option<jchtools_cross_clipboard::ReceiveLog> {
        Receiver::log(self, id)
    }

    fn copy(&self, id: u64) -> Result<(), String> {
        Receiver::copy(self, id)
    }
}

fn clipboard_command_with<R: ClipboardReceiver>(
    clipboard: &mut Option<R>,
    action: &str,
    start: impl FnOnce() -> Result<Option<R>, String>,
) -> Result<String, String> {
    if action.is_empty() {
        if let Some(receiver) = clipboard {
            receiver.reload()?;
        } else {
            *clipboard = start()?;
        }
        return Ok(String::new());
    }
    if action == "attached" {
        return Ok(clipboard.is_some().to_string());
    }
    if action == "status" {
        let mut status = clipboard
            .as_ref()
            .map_or_else(ReceiveStatus::default, ClipboardReceiver::status);
        status.error = status.error.chars().take(400).collect();
        return serde_json::to_string(&status).map_err(|error| error.to_string());
    }
    let receiver = clipboard.as_ref().ok_or("剪贴板接收未开启")?;
    let (verb, id) = action.split_once(':').ok_or("剪贴板请求无效")?;
    let id = id.parse().map_err(|_| "剪贴板日志编号无效")?;
    match verb {
        "log" => {
            let mut row = receiver.log(id).ok_or("剪贴板日志已失效")?;
            row.summary = row.summary.chars().take(400).collect();
            serde_json::to_string(&row).map_err(|error| error.to_string())
        }
        "copy" => receiver.copy(id).map(|()| String::new()),
        _ => Err("剪贴板操作不受支持".into()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use jchtools_cross_clipboard::ReceiveLog;
    use serde_json::Value;
    use std::cell::Cell;

    #[test]
    fn fresh_meeting_can_start_while_previous_task_releases_resources() {
        struct Meetings {
            delivered: mpsc::Sender<String>,
            first_release: Mutex<Option<mpsc::Receiver<()>>>,
        }
        let (delivered, tasks) = mpsc::channel();
        let (release, waiting) = mpsc::channel();
        let mut modules = Modules::new(Workers {
            context: Arc::new(Meetings {
                delivered,
                first_release: Mutex::new(Some(waiting)),
            }),
            meeting: |meetings, task| {
                let release = meetings.first_release.lock().unwrap().take();
                meetings
                    .delivered
                    .send(task.to_owned())
                    .map_err(|error| error.to_string())?;
                if let Some(release) = release {
                    release
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(|error| error.to_string())?;
                }
                Ok(())
            },
            scheduled: |_| panic!("会议不能启动计划任务"),
            pressure: |_| panic!("会议不能启动系统压力服务"),
            codeagent: |_| panic!("会议不能启动代理服务"),
        });
        let mode = AtomicU8::new(TEMPORARY);
        let maintenance = Maintenance::default();
        let first = "11111111-1111-1111-1111-111111111111";
        let second = "22222222-2222-2222-2222-222222222222";
        let first_request = format!("meeting:{first}");
        let second_request = format!("meeting:{second}");
        let request = |modules: &mut Modules<Arc<Meetings>>, command: &str, paused| {
            dispatch(&mode, &maintenance, command, || Ok(paused), modules)
        };
        assert!(request(&mut modules, &first_request, false)
            .unwrap_err()
            .contains("独立命令行"));
        assert!(request(&mut modules, "maintenance", true)
            .unwrap_err()
            .contains("独立 OCR"));
        request(&mut modules, "resident", false).unwrap();
        let status = request(&mut modules, "clipboard:status", false).unwrap();
        let status: Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["entries"], serde_json::json!([]));
        for (command, error) in [
            ("welink-forwarding:suspend", "不支持此 WeLink 后台请求"),
            ("red-zone-clipboard:suspend", "不支持此红区粘贴板请求"),
        ] {
            assert_eq!(request(&mut modules, command, false), Err(error.into()));
        }
        request(&mut modules, &first_request, false).unwrap();
        assert_eq!(tasks.recv_timeout(Duration::from_secs(2)).unwrap(), first);
        assert!(request(&mut modules, &second_request, true)
            .unwrap_err()
            .contains("正在退出"));
        assert!(matches!(tasks.try_recv(), Err(mpsc::TryRecvError::Empty)));
        request(&mut modules, &second_request, false).unwrap();
        assert_eq!(tasks.recv_timeout(Duration::from_secs(2)).unwrap(), second);
        release.send(()).unwrap();
    }

    #[test]
    fn exited_module_reports_failure_in_request_diagnostics_without_logging_task_id() {
        let task = "11111111-1111-1111-1111-111111111111";
        let ((), diagnostics) = crate::service::record_test_logs(|| {
            launch_module(Role::Meeting, task, |_| Err("任务清理失败".into()))
                .unwrap()
                .join()
                .unwrap();
        });
        assert!(diagnostics.iter().any(|fields| {
            fields
                .get("module")
                .is_some_and(|module| module == "meeting")
                && fields
                    .get("error")
                    .is_some_and(|error| error.contains("任务清理失败"))
        }));
        assert!(!diagnostics
            .iter()
            .flat_map(std::collections::BTreeMap::values)
            .any(|field| field.contains(task)));
    }

    #[test]
    fn only_live_temporary_host_can_be_promoted_and_first_promotion_wins() {
        for (request, expected) in [("login", AUTOSTART), ("resident", MANUAL)] {
            let mode = AtomicU8::new(TEMPORARY);
            assert!(route(&mode, "clipboard:status", || Ok(false))
                .unwrap_err()
                .contains("独立命令行"));
            assert_eq!(
                route(&mode, request, || Ok(false)).unwrap(),
                Route::Promoted
            );
            let other = if request == "login" {
                "resident"
            } else {
                "login"
            };
            assert_eq!(route(&mode, other, || Ok(false)).unwrap(), Route::Promoted);
            assert_eq!(mode.load(Ordering::Acquire), expected);
            assert_eq!(
                route(&mode, "clipboard:status", || Ok(false)).unwrap(),
                Route::Clipboard("status")
            );
        }
        let mode = AtomicU8::new(RETIRING);
        assert!(route(&mode, "resident", || Ok(false))
            .unwrap_err()
            .contains("正在退出"));
        assert!(route(&mode, "meeting", || Ok(false))
            .unwrap_err()
            .contains("独立命令行"));
        assert_eq!(mode.load(Ordering::Acquire), RETIRING);
    }

    #[test]
    fn module_routes_require_idle_host_and_correct_argument_shape() {
        let mode = AtomicU8::new(MANUAL);
        assert_eq!(
            route(&mode, "maintenance", || Ok(true)),
            Ok(Route::Maintenance)
        );
        assert!(route(&mode, "login", || Ok(true))
            .unwrap_err()
            .contains("正在退出"));
        let task = "11111111-2222-3333-4444-555555555555";
        for (command, expected) in [
            ("clipboard:copy:42", Route::Clipboard("copy:42")),
            ("welink-forwarding:stop", Route::Welink("stop")),
            ("red-zone-clipboard:status", Route::RedClipboard("status")),
            ("scheduled-tasks", Route::Service(Role::Scheduled, "")),
            ("system-pressure:", Route::Service(Role::Pressure, "")),
            ("codeagent", Route::Service(Role::Codeagent, "")),
            (
                "meeting:11111111-2222-3333-4444-555555555555",
                Route::Service(Role::Meeting, task),
            ),
        ] {
            assert_eq!(route(&mode, command, || Ok(false)), Ok(expected));
        }
        for command in [
            "meeting",
            "meeting:1234",
            "codeagent:stop",
            "system-pressure:now",
            "unknown",
        ] {
            assert!(route(&mode, command, || Ok(false))
                .unwrap_err()
                .contains("不支持"));
        }
    }

    #[test]
    fn maintenance_preserves_busy_rejection_and_does_not_accept_missing_host() {
        let inactive = Maintenance::default();
        assert!(request_maintenance(&inactive, Duration::ZERO)
            .unwrap_err()
            .contains("独立 OCR"));
        for outcome in [Ok(()), Err("当前有截图".into())] {
            let (send, receive) = mpsc::channel();
            let pending = Arc::new(Mutex::new(Some(send)));
            std::thread::scope(|scope| {
                let reply_value = outcome.clone();
                scope.spawn(move || {
                    let super::super::Command::Maintenance(reply) = receive.recv().unwrap() else {
                        panic!("后台应收到维护请求");
                    };
                    reply.send(reply_value).unwrap();
                });
                assert_eq!(
                    request_maintenance(&pending, Duration::from_secs(2)),
                    outcome.clone().map(|()| String::new())
                );
            });
        }
        let (send, receive) = mpsc::channel();
        let host = Arc::new(Mutex::new(Some(send)));
        assert!(request_maintenance(&host, Duration::ZERO)
            .unwrap_err()
            .contains("答复超时"));
        drop(receive);
        assert!(request_maintenance(&host, Duration::ZERO)
            .unwrap_err()
            .contains("正在退出"));

        let (send, receive) = mpsc::channel();
        let host = Arc::new(Mutex::new(Some(send)));
        std::thread::scope(|scope| {
            let retiring = host.clone();
            scope.spawn(move || {
                let request = receive.recv().unwrap();
                // 等待回执不能占用维护槽，后台仍须能停收新的维护请求。
                *retiring.try_lock().unwrap() = None;
                drop(request);
            });
            assert_eq!(
                request_maintenance(&host, Duration::from_secs(2)),
                Err("后台维护回执通道已关闭".into())
            );
        });
    }

    #[test]
    fn clipboard_receiver_starts_only_with_valid_nonempty_repository_configuration(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cross-clipboard.json");
        assert_eq!(
            activate_clipboard::<()>(dir.path(), |_| panic!("未配置仓库不能启动接收")),
            Ok(None)
        );
        std::fs::write(&path, b"{")?;
        assert!(
            activate_clipboard::<()>(dir.path(), |_| panic!("损坏配置不能启动接收"))
                .unwrap_err()
                .contains("配置无效")
        );
        let configured = Settings {
            repository: "test-repository".into(),
            ..Settings::default()
        };
        configured.save(&path)?;
        let result = activate_clipboard::<()>(dir.path(), |source| {
            assert_eq!(source, path);
            Err("接收服务无法锁定仓库".into())
        });
        assert_eq!(result, Err("接收服务无法锁定仓库".into()));
        Ok(())
    }

    #[test]
    fn clipboard_controls_preserve_log_identity_and_bound_user_visible_text() {
        struct Inbox {
            copied: Cell<Option<u64>>,
            refreshed: bool,
        }
        impl ClipboardReceiver for Inbox {
            fn reload(&mut self) -> Result<(), String> {
                self.refreshed = true;
                Ok(())
            }
            fn status(&self) -> ReceiveStatus {
                ReceiveStatus {
                    status: if self.refreshed { "暂停" } else { "接收" }.into(),
                    error: "错".repeat(401),
                    entries: vec![42],
                }
            }
            fn log(&self, id: u64) -> Option<ReceiveLog> {
                (id == 42).then(|| ReceiveLog {
                    id,
                    at: 0,
                    time: String::new(),
                    result: "成功".into(),
                    summary: "文".repeat(401),
                    size: "200 B".into(),
                    elapsed: String::new(),
                    can_copy: true,
                })
            }
            fn copy(&self, id: u64) -> Result<(), String> {
                if id != 42 {
                    return Err("未找到内容".into());
                }
                self.copied.set(Some(id));
                Ok(())
            }
        }

        let mut inbox = None;
        clipboard_command_with(&mut inbox, "", || Ok(None)).unwrap();
        assert_eq!(
            clipboard_command_with(&mut inbox, "attached", || panic!("查询不可启动接收")),
            Ok("false".into())
        );
        assert!(
            clipboard_command_with(&mut inbox, "copy:42", || panic!("查询不可启动接收"))
                .unwrap_err()
                .contains("未开启")
        );
        clipboard_command_with(&mut inbox, "", || {
            Ok(Some(Inbox {
                copied: Cell::new(None),
                refreshed: false,
            }))
        })
        .unwrap();
        let dispatch = |inbox: &mut Option<Inbox>, action| {
            clipboard_command_with(inbox, action, || panic!("接收器已运行"))
        };
        assert_eq!(dispatch(&mut inbox, "attached"), Ok("true".into()));
        dispatch(&mut inbox, "").unwrap();
        let status: Value = serde_json::from_str(&dispatch(&mut inbox, "status").unwrap()).unwrap();
        assert_eq!(status["status"], "暂停");
        assert_eq!(status["entries"], serde_json::json!([42]));
        assert_eq!(status["error"], "错".repeat(400));
        let log: Value = serde_json::from_str(&dispatch(&mut inbox, "log:42").unwrap()).unwrap();
        assert_eq!(log["id"], 42);
        assert_eq!(log["summary"], "文".repeat(400));
        assert!(dispatch(&mut inbox, "log:43")
            .unwrap_err()
            .contains("已失效"));
        assert!(dispatch(&mut inbox, "copy:43")
            .unwrap_err()
            .contains("未找到内容"));
        assert!(dispatch(&mut inbox, "copy:-1")
            .unwrap_err()
            .contains("编号无效"));
        assert!(dispatch(&mut inbox, "copy")
            .unwrap_err()
            .contains("请求无效"));
        assert!(dispatch(&mut inbox, "erase:42")
            .unwrap_err()
            .contains("不受支持"));
        dispatch(&mut inbox, "copy:42").unwrap();
        assert_eq!(inbox.unwrap().copied.get(), Some(42));
    }
}
