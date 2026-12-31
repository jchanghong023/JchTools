//! WF-09：故障发生处确定影响，诊断文字只用于排障。计时只适用于运行中的自动恢复。

use crate::{Phase, Status};
use serde::{Deserialize, Serialize};

pub const REMIND_AFTER: u64 = 60;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Cause {
    AccountChanged,
    MultipleAccounts,
    GroupUnavailable,
    History,
    Key,
    KeyRejected,
    ClientInstall,
    Login,
    StartTimeout,
    TransferLog,
    TransferProfile,
    TransferInstall,
    Upload,
    Oversize,
    Unsaved,
    Incomplete,
    Storage,
    Busy,
    Platform,
    StopTimeout,
    #[serde(other)]
    Other,
}

impl Cause {
    #[cfg(windows)]
    pub(crate) fn failure(self, reason: impl Into<String>) -> Failure {
        Failure { cause: self, reason: reason.into() }
    }

    #[cfg(windows)]
    pub(crate) fn automatic(self) -> bool {
        matches!(self, Self::Login | Self::History | Self::KeyRejected | Self::Upload | Self::TransferLog)
    }

    fn advice(self) -> &'static str {
        match self {
            Self::AccountChanged => "请切回原账号和原群，避免发错消息。",
            Self::MultipleAccounts => "请确认 WeLink 只使用需要转发的账号。",
            Self::GroupUnavailable => "请检查当前 WeLink 账号是否已加入 redomp 群。",
            Self::History => "无法读取消息，请检查 WeLink 登录状态和设置中的 DB Key。",
            Self::Key | Self::KeyRejected => "请前往「设置」检查并重新保存 WeLink DB Key。",
            Self::ClientInstall => "请检查 WeLink 客户端安装后重新启动转发。",
            Self::Login => "请启动并登录 WeLink。",
            Self::StartTimeout => "启动超时，请检查 WeLink 和 GreeneTrans 后重试。",
            Self::TransferLog => "请确认当前 Windows 用户可以正常使用 GreeneTrans。",
            Self::TransferProfile => "请从托盘退出整个工具箱，重新打开后启动转发。",
            Self::TransferInstall => "请检查 GreeneTrans 是否正确安装，再启动转发。",
            Self::Upload => "上传尚未确认，请检查 GreeneTrans 客户端。",
            Self::Oversize => "消息包过大，请联系维护人员处理待发消息。",
            Self::Unsaved => "有新消息未保存，重启转发不会自动补发。请检查磁盘空间和目录权限，并手动补发遗漏的消息。",
            Self::Incomplete => "待发数据不完整，请保留本地数据并联系维护人员。",
            Self::Storage => "无法处理本地待发数据，请检查磁盘空间和目录权限。",
            Self::Busy => "本机已有转发在运行，请先停止原来的转发。",
            Self::Platform => "请在 Windows 11 x64 上使用转发。",
            Self::StopTimeout => "尚未确认停止，请稍后再试。",
            Self::Other => "转发异常，请查看工具箱诊断日志。",
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Failure {
    pub(crate) cause: Cause,
    pub(crate) reason: String,
}

#[cfg(windows)]
impl Failure {
    pub(crate) fn storage(reason: impl Into<String>) -> Self {
        Cause::Storage.failure(reason)
    }

    pub(crate) fn history(reason: impl Into<String>) -> Self {
        Cause::History.failure(reason)
    }
}

#[cfg(windows)]
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

#[cfg(windows)]
impl std::error::Error for Failure {}

impl Status {
    pub fn label(&self) -> &'static str {
        match (self.phase, self.recovering_secs) {
            (Phase::Retrying, Some(_)) => "等待自动重试",
            (Phase::Retrying, None) if self.error.is_some() => "需要处理",
            _ => self.phase.label(),
        }
    }

    pub fn reminder(&self) -> Option<&'static str> {
        let reason = self.error.as_deref()?;
        if self.recovering_secs.is_some_and(|secs| secs < REMIND_AFTER) {
            return None;
        }
        Some(self.cause.map(Cause::advice).or_else(|| control_advice(reason)).unwrap_or_else(|| Cause::Other.advice()))
    }

    #[cfg(windows)]
    pub(crate) fn set_failure(&mut self, error: Option<&Failure>) {
        self.cause = error.map(|error| error.cause);
        if self.error.as_ref() != error.map(|error| &error.reason) {
            self.error = error.map(|error| error.reason.clone());
        }
    }
}

// 仅控制管道的纯文本拒绝和没有原因字段的旧状态需要翻译。不从文字推断能否自动恢复。
pub fn control_advice(reason: &str) -> Option<&'static str> {
    legacy_cause(reason).map(Cause::advice)
}

pub(crate) fn legacy_cause(reason: &str) -> Option<Cause> {
    let cause = match reason {
        s if s.contains("账号或群") || s.contains("其他账号") => Cause::AccountChanged,
        s if s.contains("多个 WeLink") => Cause::MultipleAccounts,
        s if s.contains("redomp") => Cause::GroupUnavailable,
        s if s.contains("历史库") || s.contains("只读连接") => Cause::History,
        s if s.contains("DB Key") => Cause::Key,
        s if s.contains("数据库组件") => Cause::ClientInstall,
        s if s.contains("登录 WeLink") || s.contains("WeLink 恢复") || s.contains("会话的 WeLink") => Cause::Login,
        s if s.contains("启动超时") => Cause::StartTimeout,
        s if s.contains("应用数据目录不可用") || s.contains("读取 GreeneTrans 日志") => Cause::TransferLog,
        s if s.contains("应用数据目录与") => Cause::TransferProfile,
        s if s.contains("安装") && s.contains("GreeneTrans") => Cause::TransferInstall,
        s if s.contains("GreeneTrans") && !s.contains("待发包路径") && !s.contains("待发包目录") => Cause::Upload,
        s if s.contains("超出内网收件大小") => Cause::Oversize,
        s if s.contains("新消息未保存") => Cause::Unsaved,
        s if s.contains("待发 ZIP 已丢失") || s.contains("待发记录") || s.contains("待发状态无效") => Cause::Incomplete,
        s if s.contains("待发") || s.contains("消息包") || s.contains("临时包")
            || s.contains("迁移用户数据") || s.contains("配置目录") => Cause::Storage,
        s if s.contains("正在启动或运行") => Cause::Busy,
        s if s.contains("Windows 11") => Cause::Platform,
        s if s.contains("未确认停止") => Cause::StopTimeout,
        _ => return None,
    };
    Some(cause)
}
