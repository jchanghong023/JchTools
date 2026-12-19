//! 红区粘贴板的控制协议。运行状态和最近上传记录由托盘后台拥有。

use serde::{Deserialize, Serialize};

#[cfg(all(test, windows))]
mod tests;

#[cfg(windows)]
mod packet;
#[cfg(windows)]
mod schedule;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod source;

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
    Listening,
    Waiting,
    Uploading,
    Stopping,
    Suspended,
}

impl Phase {
    #[must_use]
    pub const fn active(self) -> bool {
        !matches!(self, Self::Stopped | Self::Suspended)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ContentKind {
    Text,
    Image,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Outcome {
    Uploading,
    Success,
    Failed,
    Unconfirmed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Record {
    pub time: String,
    pub kind: ContentKind,
    pub bytes: u64,
    pub outcome: Outcome,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Status {
    pub phase: Phase,
    pub error: Option<String>,
    pub records: Vec<Record>,
}

#[cfg(windows)]
pub fn request(action: Action) -> Result<Status, String> {
    use jchtools_foundation::app_exit::ControlEndpoint;

    request_with(action, |command| {
        ControlEndpoint::Background.request(command)
    })
}

#[cfg(windows)]
fn request_with(
    action: Action,
    send: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Status, String> {
    use jchtools_foundation::logging;

    let (command, verb) = match action {
        Action::Start => ("red-zone-clipboard:start", "start"),
        Action::Stop => ("red-zone-clipboard:stop", "stop"),
        Action::Status => ("red-zone-clipboard:status", "status"),
    };
    let request_id = logging::new_operation_id();
    let started = std::time::Instant::now();
    let _span = logging::operation_span_with_id("red_zone_clipboard", verb, &request_id).entered();
    tracing::debug!(event = "red_clipboard_control_requested", %request_id, verb, "请求统一后台处理红区粘贴板");
    let result = send(command).and_then(|data| {
        serde_json::from_str::<Status>(&data).map_err(|_| "无法识别红区粘贴板的后台状态".into())
    });
    match &result {
        Ok(status) => {
            tracing::debug!(event = "red_clipboard_control_returned", %request_id, verb, phase = ?status.phase, elapsed_ms = logging::elapsed_ms(started), "收到红区粘贴板后台状态");
        }
        Err(error) => {
            tracing::warn!(event = "red_clipboard_control_failed", %request_id, verb, %error, elapsed_ms = logging::elapsed_ms(started), "红区粘贴板后台控制失败");
        }
    }
    result
}
