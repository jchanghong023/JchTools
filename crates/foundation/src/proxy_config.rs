//! PM 分区：持久环境变量（系统级打底、用户级覆盖）与代理配置判定纯函数。
//! 只针对四个代理变量做定向读取，不枚举无关环境变量；写入仅限用户级（PM-04）。

use std::{collections::BTreeSet, net::IpAddr};

use crate::system_proxy::SystemProxy;

#[cfg(windows)]
use std::ptr::null_mut;
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, WIN32_ERROR},
    System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_EXPAND_SZ,
        REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
    },
    UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
    },
};

/// 页面与判定关心的代理环境变量（小写口径，PM-03）。
pub const PROXY_ENV_NAMES: [&str; 4] = ["http_proxy", "https_proxy", "all_proxy", "no_proxy"];

#[cfg(windows)]
const USER_ENV_KEY: &str = "Environment";
#[cfg(windows)]
const MACHINE_ENV_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

/// 持久环境变量快照：四个代理变量在系统级与用户级的原始值（`None` 为未设置，
/// `Some("")` 为已设置为空值，两者必须区分）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PersistedEnv {
    machine: [Option<String>; 4],
    user: [Option<String>; 4],
}

/// 合并后的生效值（PM-03）：同名项用户级覆盖系统级。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveVar<'a> {
    pub value: &'a str,
    pub from_user: bool,
}

fn name_index(name: &str) -> Option<usize> {
    PROXY_ENV_NAMES
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(name))
}

impl PersistedEnv {
    pub fn read() -> Self {
        #[cfg(windows)]
        {
            Self::read_with(&WINDOWS_REGISTRY)
        }
        #[cfg(not(windows))]
        {
            Self::default()
        }
    }

    #[cfg(windows)]
    fn read_with(registry: &RegistryApi) -> Self {
        let snapshot = Self {
            machine: read_scope(registry, true),
            user: read_scope(registry, false),
        };
        tracing::info!(
            event = "persisted_env_loaded",
            machine_present = present_names(&snapshot.machine),
            user_present = present_names(&snapshot.user),
            "已读取持久环境变量"
        );
        snapshot
    }

    pub fn machine_value(&self, name: &str) -> Option<&str> {
        name_index(name).and_then(|index| self.machine[index].as_deref())
    }

    pub fn user_value(&self, name: &str) -> Option<&str> {
        name_index(name).and_then(|index| self.user[index].as_deref())
    }

    pub fn effective(&self, name: &str) -> Option<EffectiveVar<'_>> {
        let index = name_index(name)?;
        if let Some(value) = self.user[index].as_deref() {
            Some(EffectiveVar {
                value,
                from_user: true,
            })
        } else {
            self.machine[index].as_deref().map(|value| EffectiveVar {
                value,
                from_user: false,
            })
        }
    }
}

#[cfg(windows)]
fn present_names(values: &[Option<String>; 4]) -> String {
    PROXY_ENV_NAMES
        .iter()
        .zip(values.iter())
        .filter_map(|(name, value)| value.as_ref().map(|_| *name))
        .collect::<Vec<_>>()
        .join(",")
}

/// 只写用户级环境变量（PM-04）：`Some` 写入新值，`None` 删除该项。
/// 系统级永不写入，非代理变量名直接拒绝。非 Windows 平台返回错误。
pub fn write_user_proxy_var(name: &str, value: Option<&str>) -> Result<(), String> {
    #[cfg(windows)]
    {
        write_user_with(&WINDOWS_REGISTRY, name, value)
    }
    #[cfg(not(windows))]
    {
        canonical_name(name)?;
        let _ = value;
        Err("持久环境变量写入仅支持 Windows".to_owned())
    }
}

fn canonical_name(name: &str) -> Result<&'static str, String> {
    name_index(name)
        .map(|index| PROXY_ENV_NAMES[index])
        .ok_or_else(|| format!("不是受支持的代理环境变量：{name}"))
}

#[cfg(windows)]
struct RegistryApi {
    open: unsafe extern "system" fn(HKEY, *const u16, u32, REG_SAM_FLAGS, *mut HKEY) -> WIN32_ERROR,
    close: unsafe extern "system" fn(HKEY) -> WIN32_ERROR,
    query: unsafe extern "system" fn(
        HKEY,
        *const u16,
        *const u32,
        *mut REG_VALUE_TYPE,
        *mut u8,
        *mut u32,
    ) -> WIN32_ERROR,
    set: unsafe extern "system" fn(
        HKEY,
        *const u16,
        u32,
        REG_VALUE_TYPE,
        *const u8,
        u32,
    ) -> WIN32_ERROR,
    remove: unsafe extern "system" fn(HKEY, *const u16) -> WIN32_ERROR,
    broadcast: unsafe extern "system" fn(HWND, u32, usize, isize, u32, u32, *mut usize) -> isize,
}

#[cfg(windows)]
const WINDOWS_REGISTRY: RegistryApi = RegistryApi {
    open: RegOpenKeyExW,
    close: RegCloseKey,
    query: RegQueryValueExW,
    set: RegSetValueExW,
    remove: RegDeleteValueW,
    broadcast: SendMessageTimeoutW,
};

#[cfg(windows)]
struct RegistryKey<'a> {
    handle: HKEY,
    api: &'a RegistryApi,
}

#[cfg(windows)]
impl Drop for RegistryKey<'_> {
    fn drop(&mut self) {
        // SAFETY: 本对象独占成功打开的句柄。
        unsafe { (self.api.close)(self.handle) };
    }
}

#[cfg(windows)]
fn open_scope(
    api: &RegistryApi,
    machine: bool,
    access: REG_SAM_FLAGS,
) -> Result<RegistryKey<'_>, WIN32_ERROR> {
    let (root, path) = if machine {
        (HKEY_LOCAL_MACHINE, MACHINE_ENV_KEY)
    } else {
        (HKEY_CURRENT_USER, USER_ENV_KEY)
    };
    let subkey = wide_null(path);
    let mut handle = null_mut();
    // SAFETY: subkey 以 NUL 结尾，handle 是有效的输出地址。
    let status = unsafe { (api.open)(root, subkey.as_ptr(), 0, access, &raw mut handle) };
    if status == ERROR_SUCCESS {
        Ok(RegistryKey { handle, api })
    } else {
        Err(status)
    }
}

#[cfg(windows)]
fn write_user_with(registry: &RegistryApi, name: &str, value: Option<&str>) -> Result<(), String> {
    let name = canonical_name(name)?;
    let started = std::time::Instant::now();
    let value_name = wide_null(name);
    let key = open_scope(registry, false, KEY_SET_VALUE).map_err(|status| {
        tracing::warn!(
            event = "persisted_env_write_failed",
            stage = "open_user_key",
            error_code = status,
            value_name = name,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "写入用户环境变量失败"
        );
        format!("打开用户环境变量注册表键失败（错误码 {status}）")
    })?;
    let status = match value {
        Some(raw_value) => {
            let wide = wide_null(raw_value);
            let size = u32::try_from(wide.len())
                .ok()
                .and_then(|units| units.checked_mul(2))
                .ok_or_else(|| "代理地址过长".to_owned())?;
            // SAFETY: 句柄有效，名称以 NUL 结尾，size 含值的 UTF-16 终止符。
            unsafe {
                (registry.set)(
                    key.handle,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide.as_ptr().cast(),
                    size,
                )
            }
        }
        // SAFETY: 句柄有效，名称以 NUL 结尾。
        None => unsafe { (registry.remove)(key.handle, value_name.as_ptr()) },
    };
    let missing_ok = value.is_none() && status == ERROR_FILE_NOT_FOUND;
    drop(key);
    tracing::info!(
        event = "persisted_env_write_completed",
        value_name = name,
        action = if value.is_some() { "set" } else { "remove" },
        safe_value = value.map(safe_proxy_log_value),
        status,
        elapsed_ms = crate::logging::elapsed_ms(started),
        "用户环境变量写入完成"
    );
    if status != ERROR_SUCCESS && !missing_ok {
        return Err(format!("写入用户环境变量 {name} 失败（错误码 {status}）"));
    }
    broadcast_environment_change(registry);
    Ok(())
}

#[cfg(windows)]
fn safe_proxy_log_value(value: &str) -> String {
    // 畸形 userinfo 中未转义的分隔符可能让密码前缀被误判为主机。
    if value
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once(['/', '?', '#']))
        .is_some_and(|(_, tail)| tail.contains('@'))
    {
        return "[invalid_endpoint]".into();
    }
    crate::logging::safe_endpoint(value)
}

#[cfg(windows)]
fn broadcast_environment_change(registry: &RegistryApi) {
    let wide = wide_null(USER_ENV_KEY);
    let mut result = usize::MAX;
    // SAFETY: HWND_BROADCAST 为系统广播句柄；lparam 指向调用期间有效的 NUL 结尾字符串。
    unsafe {
        (registry.broadcast)(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            wide.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            5_000,
            &raw mut result,
        );
    }
}

#[cfg(windows)]
fn read_scope(registry: &RegistryApi, machine: bool) -> [Option<String>; 4] {
    let key = match open_scope(registry, machine, KEY_READ) {
        Ok(key) => key,
        Err(status) => {
            tracing::warn!(
                event = "persisted_env_read_failed",
                scope = if machine { "machine" } else { "user" },
                error_code = status,
                "打开持久环境变量注册表键失败"
            );
            return [None, None, None, None];
        }
    };
    PROXY_ENV_NAMES.map(|name| read_value(&key, name))
}

#[cfg(windows)]
fn read_value(key: &RegistryKey<'_>, name: &str) -> Option<String> {
    let value_name = wide_null(name);
    let mut kind = 0;
    let mut size = 0;
    // SAFETY: 句柄及输出地址有效，空数据指针仅查询类型和长度。
    let status = unsafe {
        (key.api.query)(
            key.handle,
            value_name.as_ptr(),
            std::ptr::null(),
            &mut kind,
            null_mut(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS || (kind != REG_SZ && kind != REG_EXPAND_SZ) {
        return None;
    }
    let mut buffer = vec![0_u16; (size as usize).div_ceil(2).max(1)];
    // SAFETY: 句柄及输出地址有效，缓冲区容量至少为 size 字节。
    let status = unsafe {
        (key.api.query)(
            key.handle,
            value_name.as_ptr(),
            std::ptr::null(),
            &mut kind,
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if size % 2 != 0 {
        return None;
    }
    decode_registry_value(status, kind, buffer.get(..size as usize / 2)?)
}

/// 注册表字符串值解码：只接受 REG_SZ/REG_EXPAND_SZ，截至首个 NUL。
#[cfg(windows)]
fn decode_registry_value(status: u32, kind: u32, buffer: &[u16]) -> Option<String> {
    if status != ERROR_SUCCESS || (kind != REG_SZ && kind != REG_EXPAND_SZ) {
        return None;
    }
    let end = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..end]))
}

#[cfg(windows)]
fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------- 规范化比较与期望值生成（PM-02/PM-04 纯函数） ----------

/// 逐项检查结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyCheck {
    Ok,
    Missing,
    Mismatch,
    Empty,
    Malformed,
    Unsupported,
}

impl ProxyCheck {
    /// 页面状态文案。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ok => "正常",
            Self::Missing => "未配置",
            Self::Mismatch => "不一致",
            Self::Empty => "空值",
            Self::Malformed => "格式错误",
            Self::Unsupported => "无法等价表示",
        }
    }
}

/// 把代理地址规范化为可比对键：scheme/主机小写、去尾点与括号、保留端口与 userinfo。
/// 解析不出主机端口或路径不是根路径时返回 `None`（格式错误）。
#[must_use]
pub fn normalize_proxy(value: &str) -> Option<String> {
    let raw = value.trim();
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(
        scheme.as_str(),
        "http" | "https" | "socks4" | "socks5" | "socks5h"
    ) {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let tail = &rest[authority_end..];
    if !tail.is_empty() && tail != "/" {
        return None;
    }
    let authority = &rest[..authority_end];
    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, authority),
    };
    if host_port.is_empty() || host_port.chars().any(char::is_whitespace) {
        return None;
    }
    let (host, port) = if let Some(inside) = host_port.strip_prefix('[') {
        let (host, after) = inside.split_once(']')?;
        let port = if after.is_empty() {
            None
        } else {
            Some(after.strip_prefix(':')?.parse::<u16>().ok()?)
        };
        (host, port)
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, Some(port.parse::<u16>().ok()?)),
            _ => (host_port, None),
        }
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let userinfo = userinfo.map_or_else(String::new, |user| format!("{user}@"));
    Some(format!(
        "{scheme}://{userinfo}{host}:{}",
        port.map_or_else(String::new, |value| value.to_string())
    ))
}

/// 以期望值（系统代理端点）判定实际值。期望为 `None` 时实际有值即残留不一致。
#[must_use]
pub fn check_endpoint(desired: Option<&str>, actual: Option<&str>) -> ProxyCheck {
    match (desired, actual) {
        (None, None) => ProxyCheck::Ok,
        (None, Some(value)) => {
            if value.trim().is_empty() {
                ProxyCheck::Empty
            } else {
                ProxyCheck::Mismatch
            }
        }
        (Some(_), None) => ProxyCheck::Missing,
        (Some(expected), Some(value)) => {
            if value.trim().is_empty() {
                return ProxyCheck::Empty;
            }
            match normalize_proxy(value) {
                Some(actual_key)
                    if Some(actual_key.as_str()) == normalize_proxy(expected).as_deref() =>
                {
                    ProxyCheck::Ok
                }
                Some(_) => ProxyCheck::Mismatch,
                None => ProxyCheck::Malformed,
            }
        }
    }
}

/// 系统代理按目标协议选端点：https 优先 https、其次 socks、其次 http；http 反之。
/// 与 `SystemProxy::endpoint_for_url` 的回退顺序一致，但不判定例外表。
#[must_use]
pub fn endpoint_for_scheme(proxy: &SystemProxy, scheme: &str) -> Option<String> {
    if !proxy.is_enabled() {
        return None;
    }
    if scheme.eq_ignore_ascii_case("https") {
        proxy
            .https_endpoint()
            .or(proxy.socks_endpoint())
            .or(proxy.http_endpoint())
    } else {
        proxy
            .http_endpoint()
            .or(proxy.socks_endpoint())
            .or(proxy.https_endpoint())
    }
    .map(ToOwned::to_owned)
}

#[derive(Default)]
struct NoProxyRules {
    all: bool,
    suffixes: BTreeSet<String>,
    networks: BTreeSet<(IpAddr, u8)>,
}

impl NoProxyRules {
    fn is_empty(&self) -> bool {
        !self.all && self.suffixes.is_empty() && self.networks.is_empty()
    }

    fn covers_suffix(&self, host: &str) -> bool {
        self.suffixes.contains(host) || self.covers_subdomain(host)
    }

    fn covers_subdomain(&self, host: &str) -> bool {
        host.match_indices('.')
            .any(|(index, _)| self.suffixes.contains(&host[index + 1..]))
    }

    fn covers_network(&self, (ip, bits): (IpAddr, u8)) -> bool {
        self.all
            || self.networks.iter().any(|&(base, prefix)| {
                if prefix == 0 || bits == 0 {
                    return (base, prefix) == (ip, bits);
                }
                let common = match (base, ip) {
                    (IpAddr::V4(a), IpAddr::V4(b)) => (a.to_bits() ^ b.to_bits()).leading_zeros(),
                    (IpAddr::V6(a), IpAddr::V6(b)) => (a.to_bits() ^ b.to_bits()).leading_zeros(),
                    _ => return false,
                };
                prefix <= bits && u32::from(prefix) <= common
            })
    }

    fn covers(&self, other: &Self) -> bool {
        self.all
            || (!other.all
                && other.networks.iter().all(|&net| self.covers_network(net))
                && other.suffixes.iter().all(|host| self.covers_suffix(host)))
    }

    fn missing_tokens(&self, existing: &Self) -> Vec<String> {
        let mut tokens = Vec::new();
        for host in &self.suffixes {
            if !self.covers_subdomain(host) && !existing.covers_suffix(host) {
                tokens.push(format!(".{host}"));
            }
        }
        for &(ip, bits) in &self.networks {
            if existing.covers_network((ip, bits)) {
                continue;
            }
            if bits == address_bits(ip) {
                tokens.push(ip.to_string());
            } else {
                tokens.push(format!("{ip}/{bits}"));
            }
        }
        tokens
    }
}

fn valid_dns_name(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn address_bits(address: IpAddr) -> u8 {
    if address.is_ipv4() {
        32
    } else {
        128
    }
}

/// curl 的全局通配仅在整串恰好是 `*` 时生效；不是列表内的通配条目。
fn curl_no_proxy_rules(value: &str) -> Option<NoProxyRules> {
    let mut rules = NoProxyRules::default();
    if value == "*" {
        rules.all = true;
        return Some(rules);
    }
    for token in value
        .split(',')
        .map(|token| token.trim_matches([' ', '\t']))
    {
        if token.is_empty() {
            continue;
        }
        if let Some((address, bits)) = token.split_once('/') {
            if bits.is_empty() || !bits.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let address: IpAddr = address.parse().ok()?;
            let bits: u8 = bits.parse().ok()?;
            if bits > address_bits(address) {
                return None;
            }
            // curl 将 0 与未指定掩码同样处理；用原掩码可避免跨版本误报一致。
            rules.networks.insert((address, bits));
            continue;
        }
        if let Ok(address) = token.parse::<IpAddr>() {
            rules.networks.insert((address, address_bits(address)));
            continue;
        }
        let host = token.strip_prefix('.').unwrap_or(token);
        let host = host.strip_suffix('.').unwrap_or(host);
        if !valid_dns_name(host) {
            return None;
        }
        rules.suffixes.insert(host.to_ascii_lowercase());
    }
    Some(rules)
}

// 仅转换按完整字节划分的 IPv4 范围；10.2*、10.*.1.* 等不能用单一网段表达。
fn ipv4_range(entry: &str) -> Option<(IpAddr, u8)> {
    let (prefix, tail) = entry.split_once(".*")?;
    if !matches!(tail, "" | ".*" | ".*.*") || entry.split('.').count() > 4 {
        return None;
    }
    let mut bytes = [0; 4];
    let mut bits = 0;
    for (index, part) in prefix.split('.').enumerate() {
        if part.starts_with(['+', '-']) || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        bytes[index] = part.parse().ok()?;
        bits += 8;
    }
    Some((IpAddr::from(bytes), bits))
}

fn windows_no_proxy_rules(proxy: &SystemProxy) -> (NoProxyRules, Vec<&str>) {
    let mut rules = NoProxyRules::default();
    let mut skipped = Vec::new();
    for entry in proxy.bypass_entries() {
        if entry == "*" {
            rules.all = true;
            return (rules, Vec::new());
        }
        let host = entry
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(entry);
        if let Ok(address) = host.parse::<IpAddr>() {
            rules.networks.insert((address, address_bits(address)));
            continue;
        }
        if let Some(range) = ipv4_range(entry) {
            rules.networks.insert(range);
            continue;
        }
        let suffix = entry
            .strip_prefix("*.")
            .map(|host| host.trim_end_matches('.'));
        if let Some(suffix) = suffix.filter(|host| {
            valid_dns_name(host)
                && host
                    .rsplit('.')
                    .next()
                    .is_some_and(|label| label.bytes().any(|byte| !byte.is_ascii_digit()))
        }) {
            rules.suffixes.insert(suffix.to_owned());
        } else {
            skipped.push(entry);
        }
    }
    (rules, skipped)
}

/// 诊断与确认预览共用同一次转换；没有建议值时不得清除原变量。
pub struct NoProxyPlan {
    pub check: ProxyCheck,
    pub replacement: Option<String>,
    pub notes: Vec<String>,
}

/// PM-02/04：先比较系统规则，再检查命令行额外要求直连的单机地址。
#[must_use]
pub fn plan_no_proxy(
    proxy: &SystemProxy,
    actual: Option<&str>,
    center: Option<IpAddr>,
) -> NoProxyPlan {
    let (mut wanted, skipped) = windows_no_proxy_rules(proxy);
    let mut notes = Vec::new();
    if !skipped.is_empty() {
        notes.push(format!(
            "NO_PROXY 跳过无法等价表示的 Windows 规则：{}。保留已有例外。",
            skipped.join(";")
        ));
    }
    let raw = actual.unwrap_or_default();
    let parsed = curl_no_proxy_rules(raw);
    let malformed = parsed.is_none();
    let current = parsed.unwrap_or_default();
    if malformed && !skipped.is_empty() {
        notes.push(
            "NO_PROXY 格式错误，无法安全合并，保留原值；无法确认 CodeAgent 中心直连。".into(),
        );
        return NoProxyPlan {
            check: ProxyCheck::Malformed,
            replacement: None,
            notes,
        };
    }
    let system_covered = current.covers(&wanted);
    let extra = center.map(|ip| (ip, address_bits(ip)));
    let additional = extra.filter(|&net| !wanted.covers_network(net));
    if let Some(net) = additional {
        wanted.networks.insert(net);
    }
    let wider = !wanted.covers(&current);
    let covered = current.covers(&wanted);
    if wider {
        notes.push("NO_PROXY 含系统列表和 CodeAgent 中心之外的直连范围。".into());
    }
    if let Some((ip, _)) = extra.filter(|&net| !current.covers_network(net)) {
        notes.push(format!(
            "NO_PROXY 缺少 CodeAgent 中心直连：{ip}（所有端口）。"
        ));
    }
    let check = if malformed {
        ProxyCheck::Malformed
    } else if !skipped.is_empty() {
        ProxyCheck::Unsupported
    } else if !wanted.is_empty() && actual.is_none() {
        ProxyCheck::Missing
    } else if !wanted.is_empty() && raw.trim().is_empty() {
        ProxyCheck::Empty
    } else if wider || !covered {
        ProxyCheck::Mismatch
    } else {
        ProxyCheck::Ok
    };
    // 已覆盖全部需求的较宽例外只提示，不为补中心缩小已有直连范围。
    let replacement = if covered && !malformed {
        None
    } else if wanted.all {
        Some("*".into())
    } else {
        let merge = !malformed
            && (!skipped.is_empty()
                || system_covered
                || extra.is_some_and(|net| {
                    current.covers_network(net) && !current.networks.contains(&net)
                }));
        if let Some(net) = additional {
            wanted.networks.remove(&net);
        }
        let empty = NoProxyRules::default();
        let retained = if merge { &current } else { &empty };
        let mut tokens = wanted.missing_tokens(retained);
        if let Some((ip, _)) = additional.filter(|&net| !retained.covers_network(net)) {
            tokens.push(ip.to_string());
        }
        if merge && !current.is_empty() {
            tokens.insert(0, raw.trim_end_matches([',', ' ', '\t']).to_owned());
        }
        Some(tokens.join(","))
    };
    NoProxyPlan {
        check,
        replacement,
        notes,
    }
}

#[cfg(all(test, windows))]
mod tests_registry;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_proxy::SystemProxy;

    fn system(server: &str, bypass: Option<&str>) -> SystemProxy {
        SystemProxy::from_registry_values(1, Some(server), bypass)
    }

    fn check_no_proxy(proxy: &SystemProxy, value: Option<&str>) -> ProxyCheck {
        plan_no_proxy(proxy, value, None).check
    }

    #[test]
    fn center_coverage_is_independent_of_windows_bypass_syntax() {
        let center = Some(IpAddr::from([10, 242, 201, 214]));
        let proxy = system("proxy:80", None);
        let plan = plan_no_proxy(&proxy, None, center);
        assert_eq!(plan.replacement.as_deref(), Some("10.242.201.214"));
        for value in [
            "10.242.201.214",
            "10.242.201.214/32",
            "10.242.201.0/24",
            "*",
        ] {
            let plan = plan_no_proxy(&proxy, Some(value), center);
            assert!(plan.replacement.is_none(), "{value}");
            assert_eq!(
                plan.check == ProxyCheck::Mismatch,
                matches!(value, "*" | "10.242.201.0/24")
            );
        }
        let windows = system("proxy:80", Some("*.corp.example;127.0.0.1"));
        let cli = "10.242.201.214,127.0.0.1,.CORP.example,.corp.example";
        assert_eq!(
            plan_no_proxy(&windows, Some(cli), center).check,
            ProxyCheck::Ok
        );
        let missing = plan_no_proxy(&windows, Some("127.0.0.1,.corp.example"), center);
        assert_eq!(
            missing.replacement.as_deref(),
            Some("127.0.0.1,.corp.example,10.242.201.214")
        );
        assert!(missing
            .notes
            .iter()
            .any(|note| note.contains("缺少 CodeAgent")));
        let wrong = plan_no_proxy(&windows, Some("*.corp.example;127.0.0.1"), center);
        assert_eq!(wrong.check, ProxyCheck::Malformed);
        assert_eq!(
            wrong.replacement.as_deref(),
            Some(".corp.example,127.0.0.1,10.242.201.214")
        );
        let wider = plan_no_proxy(&windows, Some("10.242.201.0/24"), center);
        assert_eq!(
            wider.replacement.as_deref(),
            Some("10.242.201.0/24,.corp.example,127.0.0.1")
        );
        let ranges = system(
            "proxy:80",
            Some("10.*;172.16.*.*;192.168.2.*;100.10*;10.*.3.*"),
        );
        let partial = plan_no_proxy(&ranges, Some("::1"), center);
        assert_eq!(partial.check, ProxyCheck::Unsupported);
        assert_eq!(
            partial.replacement.as_deref(),
            Some("::1,10.0.0.0/8,172.16.0.0/16,192.168.2.0/24")
        );
        assert!(
            plan_no_proxy(&ranges, partial.replacement.as_deref(), center)
                .replacement
                .is_none()
        );
    }

    // 覆盖 PM-03：合并顺序（用户覆盖系统）与大小写不敏感名称。
    #[test]
    fn persisted_merge_user_overrides_machine_case_insensitive() {
        let env = PersistedEnv {
            machine: [
                Some("http://old:8080".into()),
                None,
                Some("socks5://old:1080".into()),
                None,
            ],
            user: [
                Some("http://new:8080".into()),
                None,
                None,
                Some(".corp.example".into()),
            ],
        };
        let http = env.effective("HTTP_PROXY").expect("应有 http 生效值");
        assert_eq!(http.value, "http://new:8080");
        assert!(http.from_user);
        let all = env.effective("all_proxy").expect("应有 all 生效值");
        assert_eq!(all.value, "socks5://old:1080");
        assert!(!all.from_user);
        assert_eq!(env.effective("https_proxy"), None);
        assert_eq!(env.machine_value("http_proxy"), Some("http://old:8080"));
    }

    // 覆盖 PM-02：地址规范化、缺失/不一致/空值/格式错误四态。
    #[test]
    fn endpoint_check_states() {
        let desired = Some("http://127.0.0.1:7890");
        assert_eq!(check_endpoint(desired, None), ProxyCheck::Missing);
        assert_eq!(check_endpoint(desired, Some("")), ProxyCheck::Empty);
        assert_eq!(
            check_endpoint(desired, Some("127.0.0.1:7890")),
            ProxyCheck::Malformed
        );
        assert_eq!(
            check_endpoint(desired, Some("http://127.0.0.1:7890/path")),
            ProxyCheck::Malformed
        );
        assert_eq!(
            check_endpoint(desired, Some("http://127.0.0.1:9999")),
            ProxyCheck::Mismatch
        );
        assert_eq!(
            check_endpoint(desired, Some("HTTP://LOCALHOST:7890/")),
            ProxyCheck::Mismatch
        );
        assert_eq!(
            check_endpoint(desired, Some("http://127.0.0.1:7890")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_endpoint(None, Some("http://127.0.0.1:7890")),
            ProxyCheck::Mismatch
        );
        assert_eq!(check_endpoint(None, None), ProxyCheck::Ok);
    }

    // PM-02：域后缀大小写不敏感，拒绝端口及非 curl 分隔符。
    #[test]
    fn no_proxy_semantic_equivalence() {
        let proxy = system("127.0.0.1:7890", Some("*.corp.example"));
        assert_eq!(
            check_no_proxy(&proxy, Some(".corp.example")),
            ProxyCheck::Ok
        );
        assert_eq!(check_no_proxy(&proxy, Some("corp.example")), ProxyCheck::Ok);
        assert_eq!(
            check_no_proxy(&proxy, Some(".CORP.example., git.corp.example")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("git.corp.example")),
            ProxyCheck::Mismatch
        );
        for malformed in [
            "corp.example:8080",
            "corp.example;.other",
            "corp.example .other",
        ] {
            assert_eq!(
                check_no_proxy(&proxy, Some(malformed)),
                ProxyCheck::Malformed
            );
        }
        assert_eq!(check_no_proxy(&proxy, None), ProxyCheck::Missing);
        assert_eq!(check_no_proxy(&proxy, Some("")), ProxyCheck::Empty);
        let bare = system("127.0.0.1:7890", None);
        assert_eq!(check_no_proxy(&bare, None), ProxyCheck::Ok);
        assert_eq!(check_no_proxy(&bare, Some("")), ProxyCheck::Ok);
        assert!(plan_no_proxy(&bare, None, None).replacement.is_none());
    }

    // PM-02/PM-04：curl 的域后缀不等于 Windows 的精确主机；不能替用户扩大直连范围。
    #[test]
    fn proxy_bypass_does_not_expand_exact_hosts() {
        for (rule, curl) in [
            ("corp.example", "corp.example"),
            ("<local>", "localhost"),
            ("*zhihu.com", ".zhihu.com"),
            ("a*b.corp.example", ".corp.example"),
        ] {
            let proxy = system("127.0.0.1:7890", Some(rule));
            assert_eq!(check_no_proxy(&proxy, Some(curl)), ProxyCheck::Unsupported);
            let plan = plan_no_proxy(&proxy, Some(curl), None);
            assert!(plan.replacement.is_none());
            assert!(plan.notes[0].contains(rule));
        }
    }

    // PM-04：Windows 全通配覆盖其他规则，curl 只把独立的 `*` 识别为全通配。
    #[test]
    fn proxy_bypass_preserves_all_hosts() {
        let proxy = system("127.0.0.1:7890", Some("<local>;*;a*b.example"));
        assert_eq!(
            plan_no_proxy(&proxy, None, None).replacement.as_deref(),
            Some("*")
        );
        assert_eq!(check_no_proxy(&proxy, Some("*")), ProxyCheck::Ok);
        assert_eq!(
            check_no_proxy(&proxy, Some("*,.example")),
            ProxyCheck::Malformed
        );
        assert_eq!(check_no_proxy(&proxy, Some(" * ")), ProxyCheck::Malformed);
    }

    // PM-04：精确 IP 写裸地址，兼容旧的 /32。
    #[test]
    fn desired_env_generation() {
        let proxy = system("127.0.0.1:7890", Some("10.0.0.5;[2001:db8::1]"));
        assert_eq!(
            plan_no_proxy(&proxy, None, None).replacement.as_deref(),
            Some("10.0.0.5,2001:db8::1")
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("2001:0DB8:0:0::1,10.0.0.5/32")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("2001:db8::1,10.0.0.5")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("[2001:db8::1]:8080,10.0.0.5/32")),
            ProxyCheck::Malformed
        );
    }

    #[test]
    fn proxy_check_labels_cover_every_state() {
        assert_eq!(ProxyCheck::Ok.label(), "正常");
        assert_eq!(ProxyCheck::Missing.label(), "未配置");
        assert_eq!(ProxyCheck::Mismatch.label(), "不一致");
        assert_eq!(ProxyCheck::Empty.label(), "空值");
        assert_eq!(ProxyCheck::Malformed.label(), "格式错误");
        assert_eq!(ProxyCheck::Unsupported.label(), "无法等价表示");
    }

    #[test]
    fn normalize_proxy_covers_authority_forms_and_rejections() {
        assert_eq!(
            normalize_proxy("HTTP://User@EXAMPLE.com.:8080/"),
            Some("http://User@example.com:8080".to_string())
        );
        assert_eq!(
            normalize_proxy("socks5://[2001:DB8::1]:1080"),
            Some("socks5://2001:db8::1:1080".to_string())
        );
        assert_eq!(normalize_proxy("http://h"), Some("http://h:".to_string()));
        assert_eq!(
            normalize_proxy("http://2001:db8::1"),
            Some("http://2001:db8::1:".to_string())
        );
        for invalid in [
            "h:8080",
            "ftp://h:21",
            "http://h:8080/path",
            "http://h:8080?query",
            "http://h:port",
            "http://h:",
            "http://[::1",
            "http://[::1]x",
            "http://[::1]:port",
            "http://:8080",
            "http://h ost:8080",
            "http://",
        ] {
            assert_eq!(normalize_proxy(invalid), None, "应拒绝：{invalid}");
        }
    }

    #[test]
    fn endpoint_check_empty_and_unparseable_desired_states() {
        assert_eq!(check_endpoint(None, Some(" ")), ProxyCheck::Empty);
        assert_eq!(
            check_endpoint(Some("garbage"), Some("http://h:1")),
            ProxyCheck::Mismatch,
            "期望值不可解析、实际可解析时不是格式错误而是不一致"
        );
        assert_eq!(
            check_endpoint(Some("http://h:1"), Some("ftp://h:21")),
            ProxyCheck::Malformed
        );
        assert_eq!(
            check_endpoint(Some("socks5://H:1080"), Some("SOCKS5://h:1080/")),
            ProxyCheck::Ok
        );
    }

    #[test]
    fn endpoint_for_scheme_fallback_orders() {
        let disabled = SystemProxy::default();
        assert_eq!(endpoint_for_scheme(&disabled, "https"), None);
        let all = system("http=h1:80;https=h2:443;socks=h3:1080", None);
        assert_eq!(
            endpoint_for_scheme(&all, "HTTPS").as_deref(),
            Some("http://h2:443")
        );
        assert_eq!(
            endpoint_for_scheme(&all, "http").as_deref(),
            Some("http://h1:80")
        );
        let socks_https = system("https=h2:443;socks=h3:1080", None);
        assert_eq!(
            endpoint_for_scheme(&socks_https, "http").as_deref(),
            Some("socks5://h3:1080"),
            "http 目标其次选 socks，最后才选 https"
        );
        let socks_http = system("http=h1:80;socks=h3:1080", None);
        assert_eq!(
            endpoint_for_scheme(&socks_http, "https").as_deref(),
            Some("socks5://h3:1080")
        );
        let https_only = system("https=h2:443", None);
        assert_eq!(
            endpoint_for_scheme(&https_only, "gopher").as_deref(),
            Some("http://h2:443"),
            "未知 scheme 走 http 回退顺序"
        );
    }

    #[test]
    fn persisted_accessors_handle_unknown_and_user_scopes() {
        let env = PersistedEnv {
            machine: [Some("m-http".into()), None, None, None],
            user: [None, Some("u-https".into()), None, None],
        };
        assert_eq!(env.user_value("https_proxy"), Some("u-https"));
        assert_eq!(env.user_value("HTTPS_PROXY"), Some("u-https"));
        assert_eq!(env.user_value("http_proxy"), None);
        assert_eq!(env.machine_value("https_proxy"), None);
        assert_eq!(env.machine_value("unknown"), None);
        assert_eq!(env.user_value("unknown"), None);
        assert_eq!(env.effective("unknown"), None);
        assert_eq!(
            env.effective("http_proxy")
                .map(|value| (value.value, value.from_user)),
            Some(("m-http", false))
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn write_user_proxy_var_rejects_unknown_names_without_touching_registry() {
        assert!(write_user_proxy_var("PATH", Some("x")).is_err());
        assert!(write_user_proxy_var("http_proxy ", None).is_err());
        assert!(write_user_proxy_var("", Some("x")).is_err());
    }

    #[test]
    fn curl_cidr_tokens_validate_masks_and_addresses() {
        let proxy = system("127.0.0.1:7890", Some("*.corp.example"));
        for malformed in [
            "10.0.0.0/x",
            "10.0.0.0/",
            "999.0.0.0/24",
            "10.0.0.0/33",
            "2001:db8::1/129",
            "10.0.0.0/999999999999999999999",
        ] {
            assert_eq!(
                check_no_proxy(&proxy, Some(malformed)),
                ProxyCheck::Malformed,
                "应拒绝掩码：{malformed}"
            );
        }
        let ip_proxy = system("127.0.0.1:7890", Some("10.0.0.0"));
        assert_eq!(
            check_no_proxy(&ip_proxy, Some("10.0.0.0/32")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_no_proxy(&ip_proxy, Some("10.0.0.0/0")),
            ProxyCheck::Mismatch
        );
    }

    #[test]
    fn curl_domain_tokens_validate_dns_names() {
        let proxy = system("127.0.0.1:7890", Some("*.corp.example"));
        let long_label = "a".repeat(64);
        let long_total = [
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(63),
        ]
        .join(".");
        for malformed in [
            "-bad.example",
            "bad-.example",
            "a..b",
            "bad_name.example",
            "bad!.example",
        ] {
            assert_eq!(
                check_no_proxy(&proxy, Some(malformed)),
                ProxyCheck::Malformed,
                "应拒绝域名：{malformed}"
            );
        }
        assert_eq!(
            check_no_proxy(&proxy, Some(&long_label)),
            ProxyCheck::Malformed
        );
        assert_eq!(
            check_no_proxy(&proxy, Some(&long_total)),
            ProxyCheck::Malformed
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("\t.corp.example\t,,")),
            ProxyCheck::Ok,
            "制表符与空条目按 curl 规则忽略"
        );
    }

    #[test]
    fn windows_suffix_rules_reject_numeric_tails_and_deduplicate_nested() {
        let numeric_tail = system("127.0.0.1:7890", Some("*.example.123"));
        assert_eq!(
            check_no_proxy(&numeric_tail, Some(".example.123")),
            ProxyCheck::Unsupported
        );
        let nested = system("127.0.0.1:7890", Some("*.example;*.corp.example"));
        assert_eq!(
            plan_no_proxy(&nested, None, None).replacement.as_deref(),
            Some(".example")
        );
        let trailing_dot = system("127.0.0.1:7890", Some("*.corp.example."));
        assert_eq!(
            check_no_proxy(&trailing_dot, Some(".corp.example")),
            ProxyCheck::Ok
        );
        let ipv6_bare = system("127.0.0.1:7890", Some("::1"));
        assert_eq!(
            plan_no_proxy(&ipv6_bare, None, None).replacement.as_deref(),
            Some("::1")
        );
        assert_eq!(check_no_proxy(&ipv6_bare, Some("::1")), ProxyCheck::Ok);
    }

    #[cfg(windows)]
    #[test]
    fn registry_value_decoding_checks_kind_status_and_terminator() {
        use windows_sys::Win32::System::Registry::{REG_BINARY, REG_EXPAND_SZ, REG_SZ};
        let units = |text: &str| {
            text.encode_utf16()
                .chain(Some(0))
                .chain(Some(b'x' as u16))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            decode_registry_value(0, REG_SZ, &units("value")),
            Some("value".to_string())
        );
        assert_eq!(
            decode_registry_value(0, REG_EXPAND_SZ, &units("expanded")),
            Some("expanded".to_string())
        );
        assert_eq!(decode_registry_value(0, REG_BINARY, &units("value")), None);
        assert_eq!(decode_registry_value(2, REG_SZ, &units("value")), None);
        assert_eq!(decode_registry_value(0, REG_SZ, &[]), Some(String::new()));
        let unterminated: Vec<u16> = "tail".encode_utf16().collect();
        assert_eq!(
            decode_registry_value(0, REG_SZ, &unterminated),
            Some("tail".to_string())
        );
        assert_eq!(wide_null("v"), vec![b'v' as u16, 0]);
    }

    #[test]
    fn no_proxy_all_wildcard_must_match_exactly() {
        let all = system("127.0.0.1:7890", Some("*"));
        assert_eq!(check_no_proxy(&all, Some(".example")), ProxyCheck::Mismatch);
        let scoped = system("127.0.0.1:7890", Some("*.example"));
        assert_eq!(check_no_proxy(&scoped, Some("*")), ProxyCheck::Mismatch);
    }
}
