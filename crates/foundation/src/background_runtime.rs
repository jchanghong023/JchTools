//! 统一后台的只读运行状态；生产者发布已经发生的事件，观察者不操作业务。

use crate::tool_catalog::{capabilities, CapabilityKey};
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, MutexGuard, OnceLock};

pub const STATUS_REQUEST: &str = "status-v2";
pub const ACTIVATE_REQUEST: &str = "activate-v2";
pub const LOGIN_REQUEST: &str = "login-v2";
pub const RESIDENT_REQUEST: &str = "resident-v2";
pub const RETIRING_REPLY: &str = "retiring-v2";
pub const FOREGROUND_STATUS_REQUEST: &str = "foreground-status";
pub const FOREGROUND_CLOSED: &str = "foreground-closed";
pub const RUNTIME_MIGRATION_REQUEST: &str = "runtime-migration-v2";
pub const FILE_SERVER_STATUS_REQUEST: &str = "file-server:status";
pub const FILE_SERVER_APPLY_PREFIX: &str = "file-server:apply:";

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct RuntimeMigration {
    pub finished: bool,
    pub progress: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusVersion {
    pub generation: String,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostMode {
    Temporary,
    Manual,
    Login,
    Retiring,
}

impl HostMode {
    pub fn resident(self) -> bool {
        matches!(self, Self::Manual | Self::Login)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoginStatus {
    Enabled,
    Disabled,
    WindowsDisabled,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Disabled,
    Pending,
    Starting,
    Ready,
    Working,
    Stopping,
    Failed,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityStatus {
    #[serde(with = "key_wire")]
    pub capability: CapabilityKey,
    pub status: Status,
    pub reason: Option<String>,
}

mod key_wire {
    use super::CapabilityKey;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(key: &CapabilityKey, out: S) -> Result<S::Ok, S::Error> {
        out.serialize_str(key.as_str())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<CapabilityKey, D::Error> {
        let key = String::deserialize(input)?;
        CapabilityKey::from_id(&key)
            .ok_or_else(|| serde::de::Error::custom("未知后台能力"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub version: StatusVersion,
    pub mode: HostMode,
    pub login: LoginStatus,
    pub capabilities: Vec<CapabilityStatus>,
}

struct State {
    snapshot: StatusSnapshot,
    attached: Vec<CapabilityKey>,
}

pub struct StatusBoard(Mutex<State>);

impl StatusBoard {
    #[must_use]
    pub fn new(generation: String, mode: HostMode) -> Self {
        Self(Mutex::new(State {
            attached: Vec::new(),
            snapshot: StatusSnapshot {
            version: StatusVersion { generation, revision: 0 },
            mode,
            login: LoginStatus::Unknown,
            capabilities: capabilities().iter().map(|item| CapabilityStatus {
                capability: item.key,
                status: Status::Pending,
                reason: None,
            }).collect(),
            },
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn update_mode(&self, mode: HostMode) {
        let mut state = self.state();
        if state.snapshot.mode != mode {
            state.snapshot.mode = mode;
            state.snapshot.version.revision += 1;
        }
    }

    pub fn update_login(&self, login: LoginStatus) {
        let mut state = self.state();
        if state.snapshot.login != login {
            state.snapshot.login = login;
            state.snapshot.version.revision += 1;
        }
    }

    pub fn update(&self, capability: CapabilityKey, status: Status, reason: Option<&str>) {
        let mut state = self.state();
        if let Some(item) = state.snapshot.capabilities.iter_mut().find(|item| item.capability == capability) {
            if item.status != status || item.reason.as_deref() != reason {
                item.status = status;
                item.reason = reason.map(str::to_owned);
                state.snapshot.version.revision += 1;
            }
        }
    }

    #[must_use]
    pub fn mode(&self) -> HostMode {
        self.state().snapshot.mode
    }

    #[must_use]
    pub fn snapshot(&self) -> StatusSnapshot {
        self.state().snapshot.clone()
    }

    /// 条件查询只读取内存，未变化时不复制行或阻塞其他控制请求。
    pub fn reply(&self, previous: &str) -> Result<String, String> {
        let state = self.state();
        let snapshot = &state.snapshot;
        if let Some((generation, revision)) = previous.split_once(':') {
            let revision: u64 = revision.parse().map_err(|_| "后台状态版本无效")?;
            if snapshot.version.generation == generation && snapshot.version.revision == revision {
                return Ok(String::new());
            }
        }
        serde_json::to_string(snapshot).map_err(|_| "无法编码后台状态".into())
    }
}

impl StatusBoard {
    fn attach(&self, capability: CapabilityKey) -> Attachment<'_> {
        self.state().attached.push(capability);
        Attachment { board: self, capability }
    }

    #[must_use]
    pub fn attached_capabilities(&self) -> Vec<CapabilityKey> {
        self.state().attached.clone()
    }

    #[must_use]
    pub fn capability(&self, key: CapabilityKey) -> Option<(bool, Status)> {
        let state = self.state();
        state.snapshot.capabilities.iter().find(|item| item.capability == key)
            .map(|item| (state.attached.contains(&key), item.status))
    }
}

pub struct Attachment<'a> {
    board: &'a StatusBoard,
    capability: CapabilityKey,
}

impl Drop for Attachment<'_> {
    fn drop(&mut self) {
        let mut state = self.board.state();
        if let Some(position) = state.attached.iter().position(|key| *key == self.capability) {
            state.attached.swap_remove(position);
        }
    }
}

/// 由已取得业务租约的工作线程持有。状态失败或关闭自动触发不解除所有权。
#[must_use]
pub fn attach(capability: CapabilityKey) -> Option<Attachment<'static>> {
    host().map(|board| board.attach(capability))
}

static HOST: OnceLock<StatusBoard> = OnceLock::new();

pub fn init_host(mode: HostMode) -> &'static StatusBoard {
    HOST.get_or_init(|| StatusBoard::new(crate::logging::process_run_id().into(), mode))
}

pub fn host() -> Option<&'static StatusBoard> {
    HOST.get()
}

/// 业务包在自己的运行边界发布摘要。未作为统一后台运行时不建立观察状态。
pub fn publish(capability: CapabilityKey, status: Status, reason: Option<&str>) {
    if let Some(board) = host() {
        board.update(capability, status, reason);
    }
}

#[cfg(any(windows, test))]
fn decode(response: &str) -> Result<Option<StatusSnapshot>, String> {
    if response.is_empty() {
        Ok(None)
    } else {
        serde_json::from_str(response).map(Some).map_err(|_| "后台状态协议不兼容，请重新打开工具箱或完成更新".into())
    }
}

#[cfg(windows)]
fn request_status(request: &str) -> Result<Option<StatusSnapshot>, String> {
    let response = crate::app_exit::ControlEndpoint::Background.request_if_present(
        request, std::time::Duration::from_millis(500),
    ).map_err(|error| {
        if error == "不支持此后台模块请求" {
            "后台状态协议不兼容，请重新打开工具箱或完成更新".into()
        } else {
            error
        }
    })?.ok_or("统一后台不在运行，请重新打开工具箱")?;
    decode(&response)
}

#[cfg(windows)]
pub fn query_status() -> Result<StatusSnapshot, String> {
    request_status(STATUS_REQUEST)?.ok_or_else(|| "后台未返回状态".into())
}

/// 返回不同代次或版本的新快照；无变化时立即返回 `None`。
#[cfg(windows)]
pub fn wait_status_change(previous: &StatusVersion) -> Result<Option<StatusSnapshot>, String> {
    request_status(&format!("{STATUS_REQUEST}:{}:{}", previous.generation, previous.revision))
}

#[cfg(not(windows))]
pub fn query_status() -> Result<StatusSnapshot, String> {
    Err("当前平台不提供统一后台".into())
}

#[cfg(not(windows))]
pub fn wait_status_change(_: &StatusVersion) -> Result<Option<StatusSnapshot>, String> {
    query_status().map(Some)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn status_reads_do_not_activate_and_only_notify_on_real_changes() {
        let board = StatusBoard::new("test-old".into(), HostMode::Temporary);
        let before = decode(&board.reply("").unwrap()).unwrap().unwrap();
        assert!(before.capabilities.iter().all(|item| item.status == Status::Pending));
        let version = format!("{}:{}", before.version.generation, before.version.revision);
        assert_eq!(decode(&board.reply(&version).unwrap()), Ok(None));
        board.update(CapabilityKey::ScreenshotCopy, Status::Ready, None);
        board.update(CapabilityKey::SharedInference, Status::Failed, Some("模型不可用"));
        board.update(CapabilityKey::CrossClipboardReceive, Status::Disabled, None);
        board.update(CapabilityKey::Updates, Status::Unknown, None);
        board.update(CapabilityKey::MeetingBooking, Status::Working, None);
        let failure = format!("端口 {} 被占用，请修改端口", 47863);
        board.update(CapabilityKey::FileServer, Status::Failed, Some(&failure));
        board.update_login(LoginStatus::WindowsDisabled);
        board.update_mode(HostMode::Manual);
        let after = decode(&board.reply(&version).unwrap()).unwrap().unwrap();
        let state = |key| after.capabilities.iter().find(|item| item.capability == key).unwrap().status;
        assert_eq!(state(CapabilityKey::ScreenshotCopy), Status::Ready);
        assert_eq!(state(CapabilityKey::SharedInference), Status::Failed);
        assert_eq!(state(CapabilityKey::CrossClipboardReceive), Status::Disabled);
        assert_eq!(state(CapabilityKey::Updates), Status::Unknown);
        assert_eq!(state(CapabilityKey::MeetingBooking), Status::Working);
        let file_server = after.capabilities.iter().find(|item| item.capability == CapabilityKey::FileServer).unwrap();
        assert_eq!(file_server.status, Status::Failed);
        assert_eq!(file_server.reason.as_deref(), Some(failure.as_str()));
        assert_eq!(after.login, LoginStatus::WindowsDisabled);
        assert_eq!(after.mode, HostMode::Manual);
        board.update_login(LoginStatus::WindowsDisabled);
        board.update(CapabilityKey::FileServer, Status::Failed, Some(&failure));
        assert_eq!(board.snapshot(), after);
        assert!(board.reply("test-old:not-a-number").is_err());
    }

    #[test]
    fn attachment_is_not_inferred_from_configuration_or_capability_health() {
        let board = StatusBoard::new("resident".into(), HostMode::Manual);
        let key = CapabilityKey::CodeAgentToken;
        board.update(key, Status::Disabled, None);
        assert!(board.attached_capabilities().is_empty());
        let lifetime = board.attach(key);
        board.update(key, Status::Failed, Some("凭据不可用"));
        assert_eq!(board.attached_capabilities(), [key]);
        drop(lifetime);
        assert!(board.attached_capabilities().is_empty());
    }

    #[test]
    fn a_new_host_answers_even_if_its_revision_matches() {
        let board = StatusBoard::new("new-host".into(), HostMode::Login);
        let after = decode(&board.reply("old-host:0").unwrap()).unwrap().unwrap();
        assert_eq!(after.version.generation, "new-host");
        assert_eq!(decode(&board.reply("new-host:0").unwrap()), Ok(None));
        assert!(decode("legacy").is_err());
        assert!(!HostMode::Retiring.resident());
        assert!(after.mode.resident());
    }
}
