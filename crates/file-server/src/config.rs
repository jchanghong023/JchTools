use crate::files;
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, collections::HashMap, net::Ipv4Addr};

mod adapters;
mod storage;
pub use adapters::local_ips;
pub(crate) use storage::{lock_path, persist, staged};

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub revision: u64,
    pub port: u16,
    pub items: Vec<Item>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            revision: 0,
            port: jchtools_foundation::update_source::PORT,
            items: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub ip: String,
    pub path: String,
    pub file: String,
}

impl Default for Item {
    fn default() -> Self {
        Self {
            ip: Ipv4Addr::LOCALHOST.to_string(),
            path: String::new(),
            file: String::new(),
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        validated_routes(self).map(drop)
    }

    pub fn urls(&self, index: usize) -> Result<(String, String), String> {
        check_port(self.port)?;
        let item = self.items.get(index).ok_or("未找到对应的发布项")?;
        let ip = address(&item.ip)?;
        let path = path_key(&item.path)?;
        let mut download = format!("http://{ip}:{}", self.port);
        encode_path(&path, &mut download);
        let query = query_key(&download);
        Ok((download, query))
    }

    pub fn load() -> Result<Self, String> {
        storage::load()
    }

    pub fn stage(&self) -> Result<String, String> {
        storage::stage(self)
    }

    /// 保存回执未知时，只识别整份草稿确实出现在下一修订中的情况。
    pub fn is_committed(&self, saved: &Self) -> bool {
        self.revision.checked_add(1) == Some(saved.revision)
            && self.port == saved.port
            && self.items == saved.items
    }
}

pub(crate) fn next_revision(base: u64, draft: u64) -> Result<u64, String> {
    if draft != base {
        return Err(format!("发布配置已变化（当前修订 {base}，提交基于 {draft}），请重新加载后编辑"));
    }
    base.checked_add(1).ok_or_else(|| "发布配置修订号已用尽".into())
}

type Routes = HashMap<String, (usize, bool)>;

pub(crate) fn routes(config: &Config) -> Result<Routes, String> {
    check_port(config.port)?;
    let mut table = HashMap::with_capacity(config.items.len() * 2);
    for (index, item) in config.items.iter().enumerate() {
        address(&item.ip).map_err(|error| item_error(index, error))?;
        let download = path_key(&item.path).map_err(|error| item_error(index, error))?;
        let query = query_key(&download);
        for (key, metadata) in [(download.into_owned(), false), (query, true)] {
            if let Some((other, _)) = table.insert(key, (index, metadata)) {
                return Err(item_error(index, format!("下载或更新时间的路径与第 {} 项冲突", other + 1)));
            }
        }
    }
    Ok(table)
}

pub(crate) fn validated_routes(config: &Config) -> Result<Routes, String> {
    let table = routes(config)?;
    for (index, item) in config.items.iter().enumerate() {
        files::availability(&item.file).map_err(|error| item_error(index, error))?;
    }
    Ok(table)
}

fn item_error(index: usize, error: impl std::fmt::Display) -> String {
    format!("第 {} 项：{error}", index + 1)
}

fn check_port(port: u16) -> Result<(), String> {
    if port == 0 {
        return Err("端口必须在 1 至 65535 之间".into());
    }
    Ok(())
}

fn address(ip: &str) -> Result<Ipv4Addr, String> {
    ip.parse()
        .ok()
        .filter(|ip| is_unicast(*ip))
        .ok_or_else(|| "请选择一个有效的本机 IPv4 地址".into())
}

fn is_unicast(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_broadcast() && !ip.is_multicast()
}

pub(crate) fn request_key(target: &str) -> Option<String> {
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    path_key(path).ok().map(Cow::into_owned)
}

fn path_key(path: &str) -> Result<Cow<'_, str>, &'static str> {
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return Err("URL 路径必须以 / 开头且不能包含查询参数或片段");
    }
    let decoded = if path.contains('%') {
        Cow::Owned(decode_path(path)?)
    } else {
        Cow::Borrowed(path)
    };
    if decoded.split('/').any(|segment| segment == "." || segment == "..")
        || decoded.chars().any(|ch| ch == '\\' || ch.is_control())
    {
        return Err("URL 路径不能包含点段、反斜线或控制字符");
    }
    Ok(decoded)
}

fn decode_path(path: &str) -> Result<String, &'static str> {
    const BAD_ENCODING: &str = "URL 路径百分号编码无效";
    let mut bytes = Vec::with_capacity(path.len());
    let mut raw = path.bytes();
    while let Some(mut byte) = raw.next() {
        if byte == b'%' {
            let high = raw.next().and_then(hex_digit).ok_or(BAD_ENCODING)?;
            let low = raw.next().and_then(hex_digit).ok_or(BAD_ENCODING)?;
            byte = (high << 4) | low;
            if byte == b'/' || byte == b'\\' {
                return Err("URL 路径不能包含编码的分隔符");
            }
        }
        bytes.push(byte);
    }
    String::from_utf8(bytes).map_err(|_| "URL 路径的编码不是有效 UTF-8")
}

fn hex_digit(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

fn encode_path(path: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.reserve(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 15) as usize] as char);
        }
    }
}

fn query_key(download: &str) -> String {
    let separator = if download.ends_with('/') { "" } else { "/" };
    format!("{download}{separator}updated-at")
}
