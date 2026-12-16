//! CS-01/08/10/14：本机设置和只对当前后台实例生效的控制请求。无网络管理入口。
use super::{Monitor, Uuid};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const STORE_ERROR: &str = "共享设置存储不可用";
const MODEL: &str = "deepseek-v4.1-flash-1017";
const CENTER: (&str, u16) = ("10.242.201.214", 8317);

pub(super) fn target() -> (&'static str, u16) {
    #[cfg(feature = "test-hooks")]
    if let Some(port) = test_port() {
        return ("127.0.0.1", port);
    }
    CENTER
}

#[cfg(feature = "test-hooks")]
fn test_port() -> Option<u16> {
    let root = std::env::var_os("JCHTOOLS_TEST_STATE_DIR")?;
    if !Path::new(&root).is_absolute() {
        return None;
    }
    std::env::var("JCHTOOLS_TEST_SHARING_PORT")
        .ok()?
        .parse()
        .ok()
        .filter(|&port| port != 0)
}

pub(super) fn local_center_target() -> Option<(&'static str, u16)> {
    let address = target();
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("JCHTOOLS_TEST_STATE_DIR").is_some()
        && (address == CENTER
            || std::env::var_os("JCHTOOLS_TEST_SHARING_CENTER").as_deref()
                != Some(std::ffi::OsStr::new("1")))
    {
        return None;
    }
    local_target(address)
}

pub(super) fn local_target((host, port): (&str, u16)) -> Option<(&str, u16)> {
    // 只检查本机任一网卡是否拥有该地址，不发包，也不受 TCP 端口占用影响。
    UdpSocket::bind((host, 0)).ok().map(|_| (host, port))
}

/// 仅由正常启动的 GUI 在后台线程调用。
pub fn start_center_if_local() {
    if local_center_target().is_none() {
        return;
    }
    let ensure = || {
        let service = crate::codeagent::ensure_started()?;
        // 已有实例可能早于网卡就绪或曾遇到端口占用。检查不依赖监控快照；
        // 尚未登记实例的新后台会在登记完毕后自行判断地址。
        let c = db()?;
        if let Ok(instance) = live_instance(&c, service.pid) {
            send(&c, &instance, &Control::RecheckAddress)?;
        }
        Ok::<_, String>(())
    };
    if let Err(reason) = ensure() {
        tracing::warn!(event = "sharing_startup_failed", %reason, "无法启动共享中心后台");
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Config {
    pub models: Vec<String>,
    pub model: String,
    #[serde(default)]
    pub selected_model: String,
    #[serde(default = "default_capacity")]
    pub capacity: u32,
    pub daily_limit: Option<u64>,
    pub sharing: bool,
}

fn default_capacity() -> u32 {
    3
}

impl Default for Config {
    fn default() -> Self {
        Self {
            models: vec![MODEL.into()],
            model: MODEL.into(),
            selected_model: String::new(),
            capacity: default_capacity(),
            daily_limit: None,
            sharing: false,
        }
    }
}
impl Config {
    pub fn target(&self) -> (&'static str, u16) {
        target()
    }

    pub(super) fn authority(&self) -> String {
        let (host, port) = self.target();
        format!("{host}:{port}")
    }
    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.authority())
    }
    pub fn validate(&mut self) -> Result<(), String> {
        if !(1..=64).contains(&self.capacity) {
            return Err("并发上限应为 1～64".into());
        }
        if self
            .daily_limit
            .is_some_and(|n| n == 0 || i64::try_from(n).is_err())
        {
            return Err("每日共享上限应为正整数或不限".into());
        }
        self.model = self.model.trim().into();
        if self.models.is_empty() || self.models.len() > 64 {
            return Err("请配置 1～64 个模型".into());
        }
        let mut seen = std::collections::HashSet::new();
        for name in &mut self.models {
            if name.chars().any(char::is_control) {
                return Err("模型名不能包含控制字符".into());
            }
            *name = name.trim().into();
            if name.is_empty()
                || name.len() > 256
                || name.starts_with("codeagent/")
                || !seen.insert(name.as_str())
            {
                return Err("模型名称不能为空、重复、超过 256 字节或带 codeagent/ 前缀".into());
            }
        }
        if !seen.contains(self.model.as_str()) {
            return Err("默认模型必须在列表中".into());
        }
        let selection = self.selected_model.trim();
        if !seen.contains(selection) {
            self.selected_model.clone_from(&self.model);
        } else if selection.len() != self.selected_model.len() {
            self.selected_model = selection.into();
        }
        Ok(())
    }
}

pub(super) fn root() -> Result<PathBuf, String> {
    #[cfg(test)]
    {
        Err("单元测试不访问用户设置".into())
    }
    #[cfg(not(test))]
    {
        jchtools_foundation::xberg_settings::state_dir()
    }
}
fn db() -> Result<Connection, String> {
    let root = root()?;
    std::fs::create_dir_all(&root).map_err(|_| STORE_ERROR)?;
    open(&root)
}
pub(super) fn open(root: &Path) -> Result<Connection, String> {
    let c = Connection::open(root.join("codeagent-sharing.sqlite3")).map_err(|_| STORE_ERROR)?;
    c.busy_timeout(Duration::from_millis(500))
        .map_err(|_| STORE_ERROR)?;
    c.execute_batch(include_str!("settings.sql"))
        .map_err(|_| STORE_ERROR)?;
    Ok(c)
}
fn get<T: rusqlite::types::FromSql>(c: &Connection, k: &str) -> Result<Option<T>, String> {
    c.query_row("SELECT v FROM settings WHERE k=?1", [k], |r| r.get(0))
        .optional()
        .map_err(|_| STORE_ERROR.into())
}
fn put(c: &Connection, k: &str, v: impl rusqlite::ToSql) -> Result<(), String> {
    c.execute(
        "INSERT OR REPLACE INTO settings VALUES(?1,?2)",
        params![k, v],
    )
    .map(|_| ())
    .map_err(|_| STORE_ERROR.into())
}
pub(super) fn stored(c: &Connection) -> Result<Config, String> {
    let mut config = match get::<String>(c, "config")? {
        Some(text) => serde_json::from_str::<Config>(&text).map_err(|_| STORE_ERROR)?,
        None => Config::default(),
    };
    config.validate()?;
    Ok(config)
}
pub fn load() -> Result<Config, String> {
    stored(&db()?)
}
pub(super) fn persist(c: &Connection, config: &Config) -> Result<(), String> {
    put(
        c,
        "config",
        serde_json::to_string(config).map_err(|_| STORE_ERROR)?,
    )
}
#[derive(Serialize, Deserialize)]
pub(super) enum Control {
    Save(Config),
    RecheckAddress,
}

pub fn save(config: &Config) -> Result<(), String> {
    let mut config = config.clone();
    config.validate()?;
    let c = db()?;
    let service = crate::codeagent::status()?;
    if !service.running {
        return persist(&c, &config);
    }
    let instance = live_instance(&c, service.pid)?;
    send(&c, &instance, &Control::Save(config))
}

fn send(c: &Connection, instance: &str, action: &Control) -> Result<(), String> {
    c.execute(
        "INSERT INTO controls(instance,action,expires) VALUES(?1,?2,unixepoch()+10)",
        params![
            instance,
            serde_json::to_string(action).map_err(|_| STORE_ERROR)?
        ],
    )
    .map_err(|_| STORE_ERROR)?;
    let id = c.last_insert_rowid();
    let until = Instant::now() + Duration::from_secs(11);
    while Instant::now() < until {
        let result: Option<Option<String>> = c
            .query_row("SELECT result FROM controls WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|_| STORE_ERROR)?;
        match result {
            Some(Some(message)) => {
                let _ = c.execute("DELETE FROM controls WHERE id=?1", [id]);
                return if message.is_empty() {
                    Ok(())
                } else {
                    Err(message)
                };
            }
            None => break,
            Some(None) => std::thread::sleep(Duration::from_millis(40)),
        }
    }
    Err("共享后台未确认操作，请检查运行状态".into())
}
fn live_instance(c: &Connection, pid: Option<u32>) -> Result<String, String> {
    get::<String>(c, "instance")?
        .filter(|value| {
            value
                .split_once(':')
                .is_some_and(|(s, _)| s.parse::<u32>().ok() == pid && pid.is_some())
        })
        .ok_or_else(|| "共享后台尚未就绪".into())
}
pub(super) fn initialize(c: &Connection) -> Result<String, String> {
    let instance = format!("{}:{}", std::process::id(), Uuid::new_v4());
    let tx = c.unchecked_transaction().map_err(|_| STORE_ERROR)?;
    tx.execute_batch(
        "DELETE FROM controls;
         DELETE FROM settings WHERE k IN ('monitor','registration');
         DROP TABLE IF EXISTS node_keys;
         UPDATE settings SET v=json_remove(v,'$.certificate','$.private_key')
         WHERE k='config' AND json_type(v,'$.certificate') IS NOT NULL;",
    )
    .map_err(|_| STORE_ERROR)?;
    put(&tx, "instance", &instance)?;
    tx.commit().map_err(|_| STORE_ERROR)?;
    Ok(instance)
}
pub(super) fn pending(c: &Connection, instance: &str) -> Result<Option<(i64, Control)>, String> {
    let next:Option<(i64,String)>=c.query_row("SELECT id,action FROM controls WHERE instance=?1 AND result IS NULL AND expires>=unixepoch() ORDER BY id LIMIT 1",[instance],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(|_|STORE_ERROR)?;
    next.map(|(id, s)| {
        serde_json::from_str(&s)
            .map(|a| (id, a))
            .map_err(|_| STORE_ERROR.into())
    })
    .transpose()
}
pub(super) fn respond(c: &Connection, id: i64, message: &str) -> Result<(), String> {
    c.execute(
        "UPDATE controls SET result=?1 WHERE id=?2",
        params![message, id],
    )
    .map(|_| ())
    .map_err(|_| STORE_ERROR.into())
}
pub(super) fn publish(c: &Connection, value: &Monitor) -> Result<(), String> {
    put(
        c,
        "monitor",
        serde_json::to_string(&(chrono::Utc::now().timestamp(), value)).map_err(|_| STORE_ERROR)?,
    )
}
pub fn monitor() -> Result<Monitor, String> {
    let service = crate::codeagent::status()?;
    if !service.running {
        return Err("共享后台未运行".into());
    }
    let c = db()?;
    live_instance(&c, service.pid)?;
    let text = get::<String>(&c, "monitor")?.ok_or("正在读取共享状态")?;
    let (at, value): (i64, Monitor) = serde_json::from_str(&text).map_err(|_| STORE_ERROR)?;
    if chrono::Utc::now().timestamp().saturating_sub(at) > 5 {
        return Err("共享后台状态已过期".into());
    }
    Ok(value)
}
pub(super) fn node_id(c: &Connection) -> Result<Uuid, String> {
    if let Some(id) = get::<String>(c, "uuid")? {
        return Uuid::parse_str(&id).map_err(|_| "本机节点标识损坏".into());
    }
    let id = Uuid::new_v4();
    put(c, "uuid", id.to_string())?;
    Ok(id)
}
