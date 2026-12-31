//! WeLink 黄区转发的界面、统一后台及本地状态入口。

use serde::{Deserialize, Serialize};

mod recovery;
pub use recovery::{control_advice, Cause, REMIND_AFTER};
#[cfg(windows)]
use recovery::Failure;

#[cfg(windows)]
mod credentials;
#[cfg(windows)]
pub mod greene_trans;
#[cfg(windows)]
mod history;
#[cfg(windows)]
mod queue;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod transfer;

#[cfg(windows)]
pub use service::Controller;

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Start,
    Stop,
    Status,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum Phase {
    #[default]
    Stopped,
    Starting,
    Running,
    Batching,
    Uploading,
    Retrying,
    Stopping,
    Busy,
}

impl Phase {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stopped => "未运行",
            Self::Starting => "正在启动",
            Self::Running => "运行中",
            Self::Batching => "合并中",
            Self::Uploading => "上传中",
            Self::Retrying => "等待重试",
            Self::Stopping => "正在停止",
            Self::Busy => "本机已占用",
        }
    }

    #[must_use]
    pub const fn active(self) -> bool {
        !matches!(self, Self::Stopped | Self::Busy)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Status {
    pub phase: Phase,
    pub pid: Option<u32>,
    pub group_name: Option<String>,
    pub pending: usize,
    pub last_message: Option<String>,
    pub last_upload: Option<String>,
    pub error: Option<String>,
    /// 与旧版后台交换状态时仍可读取原有诊断字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    /// 仅自动恢复中的故障计时；需要用户处理的问题不延迟提示。
    #[serde(default)]
    pub recovering_secs: Option<u64>,
}

#[cfg(windows)]
struct Message {
    id: u64,
    time: i64,
    text: String,
    files: String,
}

#[cfg(windows)]
pub fn request(action: Action) -> Result<Status, String> {
    request_with(action, |command| {
        jchtools_foundation::app_exit::ControlEndpoint::Background.request(command)
    })
}

#[cfg(windows)]
fn request_with(
    action: Action,
    send: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Status, String> {
    use jchtools_foundation::logging;

    let (command, verb) = match action {
        Action::Start => ("welink-forwarding:start", "start"),
        Action::Stop => ("welink-forwarding:stop", "stop"),
        Action::Status => ("welink-forwarding:status", "status"),
    };
    let request_id = logging::new_operation_id();
    let started = std::time::Instant::now();
    let _span = logging::operation_span_with_id("welink_forwarding", verb, &request_id).entered();
    tracing::debug!(event = "welink_control_request", %request_id, attempt = 1, command, "请求统一后台处理 WeLink 转发");
    let result = send(command).and_then(|response| {
        serde_json::from_str::<Status>(&response)
            .map_err(|_| "无法识别 WeLink 后台返回的状态".into())
    });
    match &result {
        Ok(status) => {
            tracing::debug!(event = "welink_control_response", %request_id, attempt = 1, command, phase = ?status.phase, peer_pid = status.pid, elapsed_ms = logging::elapsed_ms(started), "收到 WeLink 后台状态");
        }
        Err(error) => {
            tracing::warn!(event = "welink_control_failed", %request_id, attempt = 1, command, %error, elapsed_ms = logging::elapsed_ms(started), "WeLink 后台控制失败");
        }
    }
    result
}

#[cfg(windows)]
pub fn key_configured() -> Result<bool, String> {
    credentials::configured()
}

#[cfg(windows)]
pub fn save_key(key: &str) -> Result<(), String> {
    with_key_lease(
        service::Lease::try_acquire,
        "请先停止 WeLink 黄区转发，再保存密钥",
        |lease| credentials::save(key, lease),
    )
}

#[cfg(windows)]
pub fn clear_key() -> Result<(), String> {
    with_key_lease(
        service::Lease::try_acquire,
        "请先停止 WeLink 黄区转发，再清除密钥",
        credentials::clear,
    )
}

#[cfg(windows)]
fn with_key_lease(
    acquire: impl FnOnce() -> Result<Option<service::Lease>, String>,
    occupied: &str,
    update: impl FnOnce(&service::Lease) -> Result<(), String>,
) -> Result<(), String> {
    let lease = acquire()?.ok_or(occupied)?;
    update(&lease)
}

#[cfg(all(test, windows))]
mod test_support;

#[cfg(test)]
mod tests;
