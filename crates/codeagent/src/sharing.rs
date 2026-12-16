//! CS-01～CS-20：仅由 CodeAgent 单实例后台承载中心和共享节点。
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
pub mod allowlist;
mod gateway;
mod http;
mod ledger;
mod login;
mod node;
mod scheduler;
mod service;
mod settings;
#[cfg(test)]
mod tests;
mod transport;
mod wire;

use chrono::Datelike;
use ledger::Ledger;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{atomic::AtomicBool, Arc, RwLock};
use uuid::Uuid;

pub use gateway::model_test;
pub use http::{node_report, test_center, test_local, usage};
pub(crate) use service::start;
pub use settings::{load, monitor, save, start_center_if_local, Config};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Monitor {
    pub center: bool,
    pub center_status: String,
    pub node_status: String,
    pub active: u32,
    pub refreshing: bool,
    pub today: u64,
    pub incomplete: bool,
    pub summary: String,
    pub nodes: Vec<NodeRow>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct NodeRow {
    pub id: String,
    pub ip: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub login: String,
    pub state: String,
    pub online: bool,
    pub ready: bool,
    pub active: u32,
    pub capacity: u32,
    pub load: String,
    pub heartbeat: String,
    pub reason: String,
    pub cooldown: u64,
    pub metrics: [Metric; 3],
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Metric {
    pub success: String,
    pub first: String,
    pub speed: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub since: String,
    pub at: String,
    pub incomplete: bool,
    /// 依次为今日、本月、累计，两个维度共用一次读取。
    pub ranges: [RangeData; 3],
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct RangeData {
    pub missing: u64,
    pub employees: Vec<UsageRow>,
    pub nodes: Vec<UsageRow>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct UsageRow {
    pub id: String,
    pub ip: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub login: String,
    pub tokens: Totals,
}
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Totals {
    pub input: u64,
    pub output: u64,
    pub total: u64,
}
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
struct Sample {
    success: bool,
    cancelled: bool,
    first_ms: Option<u64>,
    generation_ms: u64,
}

fn day() -> i32 {
    let now = chrono::Utc::now() + chrono::Duration::hours(8);
    now.year() * 10000 + now.month().cast_signed() * 100 + now.day().cast_signed()
}

fn token() -> Result<String, String> {
    #[cfg(test)]
    {
        Err("隔离测试未提供凭据".into())
    }
    #[cfg(not(test))]
    {
        crate::codeagent::read_token()
    }
}

fn refresh(cancel: &dyn Fn() -> bool) -> bool {
    jchtools_scheduled_tasks::refresh_codeagent(cancel) && !cancel() && crate::codeagent::sync_now()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum Fault {
    Invalid,
    UnknownModel,
    Forbidden,
    Auth,
    Quota(Option<u64>),
    Rate(Option<u64>),
    Busy,
    Limited,
    Offline,
    Gateway(transport::ConnectFault),
    Timeout,
    Deadline,
    Cancelled,
    Broken,
    NoCredential,
    RefreshFailed,
}
impl Fault {
    fn message(self) -> &'static str {
        match self {
            Self::Invalid => "请求参数不受支持或格式错误",
            Self::UnknownModel => "模型未配置或不可用",
            Self::Forbidden => "账号无权使用该模型",
            Self::Auth => "上游拒绝本机凭据",
            Self::Quota(_) => "节点额度已耗尽",
            Self::Rate(_) => "上游限流，请稍后重试",
            Self::Busy => "节点繁忙，请稍后重试",
            Self::Limited => "今日共享额度已用完",
            Self::Gateway(reason) => reason.message(),
            Self::Offline => "服务不可用，请检查地址和网络连接",
            Self::Timeout => "网络请求超时",
            Self::Deadline => "请求总时限已到",
            Self::Cancelled => "请求已取消",
            Self::Broken => "上游响应无效或中断",
            Self::NoCredential => "缺少本机 CodeAgent 凭据",
            Self::RefreshFailed => "刷新凭据失败",
        }
    }
    fn status(self) -> u16 {
        match self {
            Self::Invalid => 400,
            Self::UnknownModel => 404,
            Self::Forbidden => 403,
            Self::Quota(_) | Self::Rate(_) | Self::Limited => 429,
            Self::Deadline => 504,
            _ => 503,
        }
    }
    fn retry_after(self) -> Option<u64> {
        match self {
            Self::Quota(value) | Self::Rate(value) => value,
            _ => None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    request: Uuid,
    attempt: Uuid,
    day: i32,
    body: Value,
    retry: bool,
    remaining_ms: u64,
}
#[derive(Clone, Serialize, Deserialize)]
enum Event {
    Started,
    Chunk(Value),
    Usage(Totals),
    Refreshing,
    Finished(Sample, Option<Fault>),
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Advert {
    id: Uuid,
    models: Vec<String>,
    capacity: u32,
    old_load: u32,
    ready: bool,
    limited: bool,
    refreshing: bool,
}
trait Endpoint: Send + Sync {
    fn execute(
        &self,
        job: Job,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), Fault>;
}
struct Runtime {
    config: RwLock<Config>,
    ledger: Arc<Ledger>,
    pool: scheduler::Pool,
    node: Arc<node::Node>,
    stopped: AtomicBool,
}
impl Runtime {
    fn config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}
