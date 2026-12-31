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
mod software_usage;
pub use software_usage::{report_software_usage, software_usage_report, SoftwareUsageRow};
#[cfg(test)]
mod test_stream;
#[cfg(test)]
mod tests;
mod transport;
mod wire;

use chrono::Datelike;
use ledger::Ledger;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{atomic::AtomicBool, Arc, RwLock};
use std::time::Duration;
use uuid::Uuid;

const REQUEST_LIMIT: Duration = Duration::from_secs(900);
const CONNECT_LIMIT: Duration = Duration::from_secs(30);
const FIRST_OUTPUT_LIMIT: Duration = Duration::from_secs(180);
const OUTPUT_IDLE_LIMIT: Duration = Duration::from_secs(120);

pub use gateway::model_test;
pub use http::{node_report, test_center, test_center_with_sync, test_local, usage};
pub(crate) use service::start;
pub use settings::{
    is_center, load, monitor, save, save_catalog, save_preferences, save_selected_model,
    start_center_if_local, Config, CENTER_IP,
};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Monitor {
    pub center: bool,
    pub center_status: String,
    pub node_status: String,
    #[serde(default)]
    pub model_states: HashMap<String, String>,
    #[serde(default)]
    pub catalog_changed: bool,
    #[serde(default)]
    pub catalog_ws_revision: u64,
    #[serde(default)]
    pub catalog_ws_online: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_after: Option<u64>,
    // 仅节点在中心已预登记、但发送前复核拒绝时声明。旧节点缺省不能据此退账。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    not_sent: bool,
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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum InputLimit {
    Unknown,
    Tokens { max: u64, current: u64 },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum Fault {
    Invalid,
    TooLarge(InputLimit),
    UnknownModel,
    UpstreamNotFound,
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
            Self::TooLarge(_) => "上游拒绝过大的请求，请缩短输入",
            Self::UnknownModel => "模型未配置或不可用",
            Self::UpstreamNotFound => "上游未找到请求的资源",
            Self::Forbidden => "上游拒绝该模型请求",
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
            Self::TooLarge(_) => 413,
            Self::UnknownModel | Self::UpstreamNotFound => 404,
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
    proof: u64,
    attempt: Uuid,
    day: i32,
    body: Value,
    retry: bool,
    remaining_ms: u64,
}
#[derive(Clone, Serialize, Deserialize)]
enum Event {
    Started,
    StartedOn(i32),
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

// 目录代次只随 ID 新增而生成，顺序、默认值和连接代次不参与相等性判断。
#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Catalog {
    serial: u64,
    models: Vec<String>,
    model: String,
    versions: HashMap<String, Uuid>,
}

impl Catalog {
    fn updated(&self, config: &Config) -> Self {
        Self {
            serial: self
                .serial
                .saturating_add(1)
                .max(chrono::Utc::now().timestamp_micros().unsigned_abs()),
            models: config.models.clone(),
            model: config.model.clone(),
            versions: config
                .models
                .iter()
                .map(|id| {
                    (
                        id.clone(),
                        self.versions.get(id).copied().unwrap_or_else(Uuid::new_v4),
                    )
                })
                .collect(),
        }
    }

    fn validate(&self) -> Result<(), String> {
        let mut config = Config {
            models: self.models.clone(),
            model: self.model.clone(),
            ..Config::default()
        };
        config.validate()?;
        if self.serial == 0
            || config.models != self.models
            || config.model != self.model
            || self.models.len() != self.versions.len()
            || self
                .models
                .iter()
                .any(|id| self.versions.get(id).is_none_or(Uuid::is_nil))
        {
            return Err("中心模型目录无效".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Report {
    advert: Advert,
    versions: HashMap<String, Uuid>,
    revision: u64,
    proofs: HashMap<String, u64>,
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
    receipts: Arc<wire::Receipts>,
    local_publication: std::sync::Mutex<()>,
    root: PathBuf,
    catalog: RwLock<Arc<Catalog>>,
    config: RwLock<Config>,
    ledger: Arc<Ledger>,
    pool: Arc<scheduler::Pool>,
    node: Arc<node::Node>,
    stopped: AtomicBool,
}
impl Runtime {
    fn catalog(&self) -> Arc<Catalog> {
        self.catalog
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    fn config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}
