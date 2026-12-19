//! 通用后台：接收原启动入口发来的模块激活请求。模块保留各自的业务互斥和停止规则。
use jchtools_cross_clipboard::{ReceiveStatus, Receiver, Settings};
use jchtools_foundation::app_exit::{self, ControlEndpoint};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    mpsc, Arc, Mutex,
};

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
    let mut clipboard = None;
    let mut welink = None;
    let mut red_clipboard = None;
    listener.start(move |request| {
        if request == "maintenance" {
            let sender = maintenance
                .lock()
                .map_err(|_| "后台维护入口状态异常")?
                .clone()
                .ok_or("独立 OCR 正在运行，请稍后维护")?;
            let (reply, waiting) = mpsc::sync_channel(1);
            sender
                .send(super::Command::Maintenance(reply))
                .map_err(|_| "后台正在退出")?;
            return waiting
                .recv_timeout(std::time::Duration::from_secs(35))
                .map_err(|_| "等待后台维护答复超时")?
                .map(|()| String::new());
        }
        if app_exit::paused() || app_exit::exiting()? {
            return Err("秒启工具箱正在退出".into());
        }
        if matches!(request.as_str(), "resident" | "login") {
            let next = if request == "login" {
                AUTOSTART
            } else {
                MANUAL
            };
            return match mode.compare_exchange(TEMPORARY, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Err(RETIRING) => Err("临时推理后台正在退出，请稍后重试".into()),
                _ => Ok(String::new()),
            };
        }
        if matches!(mode.load(Ordering::Acquire), TEMPORARY | RETIRING) {
            return Err("当前后台仅为独立命令行提供推理".into());
        }
        let (module, argument) = request.split_once(':').unwrap_or((&request, ""));
        if module == "clipboard" {
            return clipboard_command(&mut clipboard, argument);
        }
        if module == "welink-forwarding" {
            return welink
                .get_or_insert_with(jchtools_welink_forwarding::Controller::default)
                .command(argument);
        }
        if module == "red-zone-clipboard" {
            return red_clipboard
                .get_or_insert_with(jchtools_red_zone_clipboard::Controller::default)
                .command(argument);
        }
        let worker: fn(&str) -> Result<(), String>;
        let role = match (module, argument.is_empty()) {
            ("scheduled-tasks", true) => {
                worker = |_| jchtools_scheduled_tasks::serve();
                "scheduled-tasks"
            }
            ("system-pressure", true) => {
                worker = |_| jchtools_system_pressure::serve();
                "system-pressure"
            }
            ("codeagent", true) => {
                worker = |_| jchtools_codeagent::codeagent::serve();
                "codeagent"
            }
            ("meeting", false) if argument.len() == 36 => {
                worker = |task| jchtools_meeting_booking::service(Some(task));
                "meeting"
            }
            _ => return Err("不支持此后台模块请求".into()),
        };
        // 各模块的业务租约决定是否启动；上一个任务刚放锁仍在发通知时，不能吞掉新任务。
        let argument = argument.to_owned();
        let span = tracing::Span::current();
        std::thread::Builder::new()
            .name(role.into())
            .spawn(move || {
                let _entered = span.enter();
                if let Err(error) = worker(&argument) {
                    tracing::error!(module = role, %error, "统一后台模块停止异常");
                }
            })
            .map_err(|error| format!("无法启动后台模块：{error}"))?;
        Ok(String::new())
    })
}

fn clipboard_command(clipboard: &mut Option<Receiver>, action: &str) -> Result<String, String> {
    if action.is_empty() {
        if let Some(receiver) = clipboard {
            receiver.reload()?;
        } else {
            let path =
                jchtools_foundation::xberg_settings::state_dir()?.join("cross-clipboard.json");
            if !Settings::load(&path)?.repository.is_empty() {
                *clipboard = Some(Receiver::start(path)?);
            }
        }
        return Ok(String::new());
    }
    if action == "status" {
        let mut status = clipboard
            .as_ref()
            .map_or_else(ReceiveStatus::default, Receiver::status);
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
