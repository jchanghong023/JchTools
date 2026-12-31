//! CS-01/08/10/14：本机设置和只对当前后台实例生效的控制请求。无网络管理入口。
use super::{Catalog, Monitor, Uuid};
use crate::codeagent::{self, Status};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

const STORE_ERROR: &str = "共享设置存储不可用";
pub(super) const MODEL: &str = "deepseek-v4.1-flash-1017";
pub const CENTER_IP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(10, 242, 201, 214);

pub(super) fn target() -> (&'static str, u16) {
    static HOST: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| CENTER_IP.to_string());
    (&HOST, 8317)
}

pub fn is_center() -> bool {
    local_center_target().is_some()
}

pub(super) fn local_center_target() -> Option<(&'static str, u16)> {
    local_target(target())
}

pub(super) fn local_target(target: (&str, u16)) -> Option<(&str, u16)> {
    // 只检查本机任一网卡是否拥有该地址，不发包，也不受 TCP 端口占用影响。
    target_if_local(target, |host| UdpSocket::bind((host, 0)).is_ok())
}

fn target_if_local(
    (host, port): (&str, u16),
    owns_address: impl FnOnce(&str) -> bool,
) -> Option<(&str, u16)> {
    owns_address(host).then_some((host, port))
}

/// 由统一后台在正常前台激活后调用；非中心机器跳过中心监听，凭据维护独立启动。
pub fn start_center_if_local() {
    use jchtools_foundation::{background_runtime::{publish, Status}, tool_catalog::CapabilityKey};
    let center = is_center();
    if !center {
        publish(CapabilityKey::CodeAgentCenter, Status::Disabled, Some("当前机器不持有固定中心地址"));
        return;
    }
    if let Err(reason) = start_local(center, codeagent::ensure_started, db, send) {
        publish(CapabilityKey::CodeAgentCenter, Status::Failed, Some("固定中心启动失败"));
        tracing::warn!(event = "sharing_startup_failed", %reason, "无法启动共享中心后台");
    }
}

fn start_local(
    center: bool,
    ensure_started: impl FnOnce() -> Result<Status, String>,
    open: impl FnOnce() -> Result<Connection, String>,
    deliver: impl FnOnce(&Connection, &str, &Control) -> Result<(), String>,
) -> Result<(), String> {
    if !center {
        return Ok(());
    }
    let service = ensure_started()?;
    // 已有实例可能早于网卡就绪或曾遇到端口占用。检查不依赖监控快照；
    // 尚未登记实例的新后台会在登记完毕后自行判断地址。
    let c = open()?;
    if let Ok(instance) = live_instance(&c, service.pid) {
        deliver(&c, &instance, &Control::RecheckAddress)?;
    }
    Ok(())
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
    pub fn validate_preferences(&self) -> Result<(), String> {
        if !(1..=64).contains(&self.capacity) {
            return Err("并发上限应为 1～64".into());
        }
        if self
            .daily_limit
            .is_some_and(|n| n == 0 || i64::try_from(n).is_err())
        {
            return Err("每日共享上限应为正整数或不限".into());
        }
        Ok(())
    }
    pub fn validate(&mut self) -> Result<(), String> {
        self.validate_preferences()?;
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
        use jchtools_foundation::app_paths::{group_dir, state_dir, Group};
        group_dir(&state_dir()?, Group::CodeAgentSharing)
    }
}
pub(super) fn db() -> Result<Connection, String> {
    open_local(&root()?)
}
fn open_local(root: &Path) -> Result<Connection, String> {
    std::fs::create_dir_all(root).map_err(|_| STORE_ERROR)?;
    open(root)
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
fn raw(c: &Connection) -> Result<Config, String> {
    get::<String>(c, "config")?
        .map(|text| serde_json::from_str(&text).map_err(|_| STORE_ERROR.to_owned()))
        .transpose()
        .map(Option::unwrap_or_default)
}

fn cached(c: &Connection) -> Result<Option<String>, String> {
    get(c, "remote_catalog")
}

pub(super) fn stored_for(c: &Connection, center: bool) -> Result<Config, String> {
    let mut config = raw(c)?;
    if !center {
        let Some(text) = cached(c)? else {
            config.validate_preferences()?;
            config.models.clear();
            config.model.clear();
            config.selected_model.clear();
            return Ok(config);
        };
        let catalog: Catalog = serde_json::from_str(&text).map_err(|_| STORE_ERROR)?;
        config.models = catalog.models;
        config.model = catalog.model;
    }
    config.validate()?;
    Ok(config)
}

pub(super) fn stored(c: &Connection) -> Result<Config, String> {
    stored_for(c, is_center())
}

pub fn load() -> Result<Config, String> {
    load_from(db()?, stored)
}

fn load_from(
    mut c: Connection,
    read: impl FnOnce(&Connection) -> Result<Config, String>,
) -> Result<Config, String> {
    let tx = c.transaction().map_err(|_| STORE_ERROR)?;
    read(&tx)
}

fn write_config(c: &Connection, config: &Config) -> Result<(), String> {
    put(
        c,
        "config",
        serde_json::to_string(config).map_err(|_| STORE_ERROR)?,
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Cache {
    Current,
    Stale,
}

// 健康查询和 WS 共用中心持久化序号。较早发出的任一通道响应不能回滚个人选择。
pub(super) fn cache(c: &Connection, catalog: &Catalog, websocket: bool) -> Result<Cache, String> {
    catalog.validate()?;
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| STORE_ERROR)?;
    let old = cached(&tx)?.and_then(|text| serde_json::from_str::<Catalog>(&text).ok());
    if let Some(item) = &old {
        if item.serial > catalog.serial {
            return if websocket {
                Ok(Cache::Stale)
            } else {
                Err("目录已变化，已忽略较早的结果".into())
            };
        }
        if item.serial == catalog.serial && item != catalog {
            return Err("同一版本的模型目录内容不一致".into());
        }
    }
    if websocket {
        put(&tx, "ws_revision", ws_revision(&tx).saturating_add(1))?;
    }
    if old.as_ref() == Some(catalog) {
        return tx
            .commit()
            .map(|()| Cache::Current)
            .map_err(|_| STORE_ERROR.into());
    }
    let text = serde_json::to_string(catalog).map_err(|_| STORE_ERROR)?;
    let mut config = raw(&tx)?;
    if !catalog.models.contains(&config.selected_model) {
        if !config.selected_model.is_empty() {
            put(&tx, "selection_changed", true)?;
        }
        config.selected_model.clone_from(&catalog.model);
        write_config(&tx, &config)?;
    }
    put(&tx, "remote_catalog", text)?;
    tx.commit()
        .map(|()| Cache::Current)
        .map_err(|_| STORE_ERROR.into())
}

pub(super) fn ws_revision(c: &Connection) -> u64 {
    get(c, "ws_revision").ok().flatten().unwrap_or_default()
}

pub(super) fn changed(c: &Connection) -> bool {
    get::<bool>(c, "selection_changed")
        .ok()
        .flatten()
        .unwrap_or(false)
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum Section {
    All,
    Catalog,
    Preferences,
    Selection,
     Limits,
}

// 同一个 ID 跨中心重启保留代次；删除、重加（即使期间没有节点在线）也必须换代。
pub(super) fn center_catalog(c: &Connection, config: &Config) -> Result<Catalog, String> {
    let previous: Catalog = get::<String>(c, "center_catalog")?
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    if previous.models == config.models
        && previous.model == config.model
        && previous.validate().is_ok()
    {
        return Ok(previous);
    }
    let catalog = previous.updated(config);
    put(
        c,
        "center_catalog",
        serde_json::to_string(&catalog).map_err(|_| STORE_ERROR)?,
    )?;
    Ok(catalog)
}

pub(super) fn apply(
    c: &Connection,
    config: &Config,
    section: Section,
    center: bool,
) -> Result<(Config, Option<Catalog>), String> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| STORE_ERROR)?;
    let mut next = stored_for(&tx, center)?;
    let previous = next.selected_model.clone();
    if matches!(section, Section::All | Section::Catalog) {
        if !center
            && (matches!(section, Section::Catalog)
                || config.models != next.models
                || config.model != next.model)
        {
            return Err("仅中心电脑可修改模型目录和默认项".into());
        }
        next.models.clone_from(&config.models);
        next.model.clone_from(&config.model);
    }
    if matches!(section, Section::All | Section::Preferences) {
        next.sharing = config.sharing;
     }
     if matches!(section, Section::All | Section::Preferences | Section::Limits) {
        next.capacity = config.capacity;
        next.daily_limit = config.daily_limit;
    }
    if matches!(section, Section::Selection) && !next.models.contains(&config.selected_model) {
        return Err("所选模型已从中心目录移除，请重新选择".into());
    }
    if matches!(section, Section::All | Section::Selection) && !config.selected_model.is_empty() {
        next.selected_model.clone_from(&config.selected_model);
    }
    if center || !next.models.is_empty() {
        next.validate()?;
    } else {
        next.validate_preferences()?;
        next.selected_model.clear();
    }
    if next.selected_model != previous {
        put(
            &tx,
            "selection_changed",
            !previous.is_empty() && !next.models.contains(&previous),
        )?;
    }
    // 普通节点的快照永远不写入中心目录；角色切换后不能把远端缓存变成中心设置。
    let catalog = if center {
        write_config(&tx, &next)?;
        Some(center_catalog(&tx, &next)?)
    } else {
        let mut local = raw(&tx)?;
        local.sharing = next.sharing;
        local.capacity = next.capacity;
        local.daily_limit = next.daily_limit;
        if !next.selected_model.is_empty() {
            local.selected_model.clone_from(&next.selected_model);
        }
        write_config(&tx, &local)?;
        None
    };
    tx.commit().map_err(|_| STORE_ERROR)?;
    Ok((next, catalog))
}

#[derive(Serialize, Deserialize)]
pub(super) enum Control {
    Save(Config),
    Update(Config, Section),
    Probe(String, Uuid),
    RecheckAddress,
}

pub fn save(config: &Config) -> Result<(), String> {
    update(config, Section::All)
}
pub fn save_catalog(config: &Config) -> Result<(), String> {
    update(config, Section::Catalog)
}
 impl Config {
     pub fn save_limits(&self) -> Result<(), String> {
         update(self, Section::Limits)
     }
 }
 pub fn save_preferences(
     config: &Config,
     start_host: impl FnOnce() -> Result<(), String>,
 ) -> Result<(), String> {
     if !config.sharing {
         return update(config, Section::Preferences);
     }
     let result = update_with(
         config,
         Section::Preferences,
         jchtools_foundation::app_exit::paused(),
         db,
         || codeagent::ensure_started_with_host(start_host),
         is_center,
         send,
     );
     if let Err(error) = &result {
         tracing::warn!(
             event = "sharing_activation_failed",
             reason = %jchtools_foundation::logging::safe_error(error),
             "本机共享开启未获后台确认"
         );
     }
     result
 }
pub fn save_selected_model(config: &Config) -> Result<(), String> {
    update(config, Section::Selection)
}
fn update(config: &Config, section: Section) -> Result<(), String> {
    update_with(
        config,
        section,
        jchtools_foundation::app_exit::paused(),
        db,
        codeagent::status,
        is_center,
        send,
    )
}

fn update_with(
    config: &Config,
    section: Section,
    paused: bool,
    open: impl FnOnce() -> Result<Connection, String>,
    status: impl FnOnce() -> Result<Status, String>,
    center: impl FnOnce() -> bool,
    deliver: impl FnOnce(&Connection, &str, &Control) -> Result<(), String>,
) -> Result<(), String> {
    if paused {
        return Err("应用正在退出，暂不受理共享设置更新".into());
    }
    let c = open()?;
     let service = status()?;
     let enabling = config.sharing && matches!(section, Section::All | Section::Preferences);
     if !service.running {
         if enabling {
             return Err("共享后台未运行，无法开启本机共享".into());
         }
         return apply(&c, config, section, center()).map(|_| ());
     }
     let instance = if enabling {
         // 维护 PID 发布早于共享线程登记。只等待登记，投递后不重发。
         let deadline = Instant::now() + Duration::from_secs(5);
         wait_for_instance(&c, service.pid, || {
             if Instant::now() >= deadline || jchtools_foundation::app_exit::paused() {
                 return false;
             }
             std::thread::sleep(Duration::from_millis(50));
             true
         })?
     } else {
         live_instance(&c, service.pid)?
     };
    deliver(&c, &instance, &Control::Update(config.clone(), section))
}

pub(super) fn manual(model: &str, request_id: Uuid) -> Result<(), String> {
    manual_with(
        model,
        request_id,
        codeagent::status,
        db,
        super::node::probe,
        send,
    )
}

fn manual_with(
    model: &str,
    request_id: Uuid,
    status: impl FnOnce() -> Result<Status, String>,
    open: impl FnOnce() -> Result<Connection, String>,
    probe: impl FnOnce(&str) -> Result<(), super::Fault>,
    deliver: impl FnOnce(&Connection, &str, &Control) -> Result<(), String>,
) -> Result<(), String> {
    let service = status()?;
    if !service.running {
        // 尚未投递控制请求时才能直测。回执超时不重发。
        return probe(model).map_err(|fault| fault.message().to_owned());
    }
    let c = open()?;
    let instance = live_instance(&c, service.pid)?;
    deliver(&c, &instance, &Control::Probe(model.to_owned(), request_id))
}

fn send(c: &Connection, instance: &str, action: &Control) -> Result<(), String> {
    send_with(
        c,
        instance,
        action,
        jchtools_foundation::app_exit::paused(),
        Instant::now,
        std::thread::sleep,
    )
}

fn send_with(
    c: &Connection,
    instance: &str,
    action: &Control,
    paused: bool,
    now: impl Fn() -> Instant,
    wait: impl FnMut(Duration),
) -> Result<(), String> {
    if paused {
        return Err("应用正在退出，暂不受理共享操作".into());
    }
    c.execute(
        "INSERT INTO controls(instance,action,expires) VALUES(?1,?2,unixepoch()+10)",
        params![
            instance,
            serde_json::to_string(action).map_err(|_| STORE_ERROR)?
        ],
    )
    .map_err(|_| STORE_ERROR)?;
    let id = c.last_insert_rowid();
    await_response(c, id, action, now, wait)
}

fn await_response(
    c: &Connection,
    id: i64,
    action: &Control,
    now: impl Fn() -> Instant,
    mut wait: impl FnMut(Duration),
) -> Result<(), String> {
    // 只给已领取的测试延长等待时间，后台未响应时仍快速结束。
    let claim_by = now() + Duration::from_secs(11);
    let until = if matches!(action, Control::Probe(..)) {
        claim_by + super::REQUEST_LIMIT + Duration::from_secs(6)
    } else {
        claim_by
    };
    while now() < until {
        let result: Option<(Option<String>, bool)> = c
            .query_row("SELECT result,expires=0 FROM controls WHERE id=?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .map_err(|_| STORE_ERROR)?;
        match result {
            Some((Some(message), _)) => {
                let _ = c.execute("DELETE FROM controls WHERE id=?1", [id]);
                return if message.is_empty() {
                    Ok(())
                } else {
                    Err(message)
                };
            }
            Some((None, claimed)) if claimed || now() < claim_by => wait(Duration::from_millis(40)),
            _ => break,
        }
    }
    Err("共享后台未确认操作，请检查运行状态".into())
}
 fn live_instance(c: &Connection, pid: Option<u32>) -> Result<String, String> {
     wait_for_instance(c, pid, || false)
 }
 fn wait_for_instance(
     c: &Connection,
     pid: Option<u32>,
     mut wait: impl FnMut() -> bool,
 ) -> Result<String, String> {
     let pid = pid.ok_or("共享后台尚未就绪")?;
     loop {
         if let Some(instance) = get::<String>(c, "instance")?.filter(|value| {
             value.split_once(':').is_some_and(|(s, _)| s.parse::<u32>().ok() == Some(pid))
         }) {
             return Ok(instance);
         }
         if !wait() {
             return Err("共享后台尚未就绪".into());
         }
     }
 }
pub(super) fn initialize(c: &Connection) -> Result<String, String> {
    let instance = format!("{}:{}", std::process::id(), Uuid::new_v4());
    let tx = c.unchecked_transaction().map_err(|_| STORE_ERROR)?;
    tx.execute_batch(
        "DELETE FROM controls;
         DELETE FROM settings WHERE k IN ('monitor','monitor_nodes','registration');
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
pub(super) fn claim_probe(c: &Connection, id: i64) -> Result<(), String> {
    c.execute("UPDATE controls SET expires=0 WHERE id=?1", [id])
        .map(|_| ())
        .map_err(|_| STORE_ERROR.into())
}
pub(super) fn respond(c: &Connection, id: i64, message: &str) -> Result<(), String> {
    c.execute(
        "UPDATE controls SET result=?1 WHERE id=?2",
        params![message, id],
    )
    .map(|_| ())
    .map_err(|_| STORE_ERROR.into())
}
pub(super) fn publish(c: &Connection, mut value: Monitor) -> Result<(), String> {
    let at = chrono::Utc::now().timestamp();
    let nodes = std::mem::take(&mut value.nodes);
    let text = serde_json::to_string(&(at, &value)).map_err(|_| STORE_ERROR)?;
    if !value.center {
        return put(c, "monitor", text);
    }
    let tx = c.unchecked_transaction().map_err(|_| STORE_ERROR)?;
    put(&tx, "monitor", text)?;
    put(
        &tx,
        "monitor_nodes",
        serde_json::to_string(&nodes).map_err(|_| STORE_ERROR)?,
    )?;
    tx.commit().map_err(|_| STORE_ERROR.into())
}
pub fn monitor(include_nodes: bool) -> Result<Monitor, String> {
    monitor_with(include_nodes, codeagent::status, db, || {
        chrono::Utc::now().timestamp()
    })
}

fn monitor_with(
    include_nodes: bool,
    status: impl FnOnce() -> Result<Status, String>,
    open: impl FnOnce() -> Result<Connection, String>,
    now: impl FnOnce() -> i64,
) -> Result<Monitor, String> {
    let service = status()?;
    if !service.running {
        return Err("共享后台未运行".into());
    }
    let c = open()?;
    let tx = c.unchecked_transaction().map_err(|_| STORE_ERROR)?;
    live_instance(&tx, service.pid)?;
    let text = get::<String>(&tx, "monitor")?.ok_or("正在读取共享状态")?;
    let (at, mut value): (i64, Monitor) = serde_json::from_str(&text).map_err(|_| STORE_ERROR)?;
    if now().saturating_sub(at) > 5 {
        return Err("共享后台状态已过期".into());
    }
    if include_nodes && value.center {
        if let Some(text) = get::<String>(&tx, "monitor_nodes")? {
            value.nodes = serde_json::from_str(&text).map_err(|_| STORE_ERROR)?;
        }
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
