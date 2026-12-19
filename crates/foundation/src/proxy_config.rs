//! PM 分区：持久环境变量（系统级打底、用户级覆盖）与代理配置判定纯函数。
//! 只针对四个代理变量做定向读取，不枚举无关环境变量；写入仅限用户级（PM-04）。

use std::{collections::BTreeSet, net::IpAddr};

use crate::system_proxy::SystemProxy;

/// 页面与判定关心的代理环境变量（小写口径，PM-03）。
pub const PROXY_ENV_NAMES: [&str; 4] = ["http_proxy", "https_proxy", "all_proxy", "no_proxy"];

const USER_ENV_KEY: &str = "Environment";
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
            let snapshot = Self {
                machine: read_scope(true),
                user: read_scope(false),
            };
            tracing::info!(
                event = "persisted_env_loaded",
                machine_present = present_names(&snapshot.machine),
                user_present = present_names(&snapshot.user),
                "已读取持久环境变量"
            );
            snapshot
        }
        #[cfg(not(windows))]
        {
            Self::default()
        }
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
    let canonical = PROXY_ENV_NAMES
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("不是受支持的代理环境变量：{name}"))?;
    #[cfg(windows)]
    {
        write_user_windows(canonical, value)
    }
    #[cfg(not(windows))]
    {
        let _ = value;
        Err("持久环境变量写入仅支持 Windows".to_owned())
    }
}

#[cfg(windows)]
fn write_user_windows(name: &str, value: Option<&str>) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY_CURRENT_USER,
        KEY_SET_VALUE, REG_SZ,
    };
    let started = std::time::Instant::now();
    let subkey = wide_null(USER_ENV_KEY);
    let value_name = wide_null(name);
    let mut key = std::ptr::null_mut();
    // SAFETY: 键名以 NUL 结尾；只以 KEY_SET_VALUE 打开当前用户 Environment 键。
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &raw mut key,
        )
    };
    if status != 0 {
        tracing::warn!(
            event = "persisted_env_write_failed",
            stage = "open_user_key",
            error_code = status,
            value_name = name,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "写入用户环境变量失败"
        );
        return Err(format!("打开用户环境变量注册表键失败（错误码 {status}）"));
    }
    // SAFETY: key 由 RegOpenKeyExW 成功打开且只关闭一次；数组 buffers 在调用期间有效。
    let status = unsafe {
        match value {
            Some(raw_value) => {
                let wide = wide_null(raw_value);
                let size = u32::try_from(wide.len() * 2).map_err(|_| "代理地址过长".to_owned())?;
                RegSetValueExW(
                    key,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide.as_ptr().cast(),
                    size,
                )
            }
            None => RegDeleteValueW(key, value_name.as_ptr()),
        }
    };
    let missing_ok = value.is_none() && status == 2; // ERROR_FILE_NOT_FOUND
                                                     // SAFETY: 同上，句柄成功打开后只关闭一次。
    unsafe { RegCloseKey(key) };
    tracing::info!(
        event = "persisted_env_write_completed",
        value_name = name,
        action = if value.is_some() { "set" } else { "remove" },
        safe_value = value.map(crate::logging::safe_endpoint),
        status,
        elapsed_ms = crate::logging::elapsed_ms(started),
        "用户环境变量写入完成"
    );
    if status != 0 && !missing_ok {
        return Err(format!("写入用户环境变量 {name} 失败（错误码 {status}）"));
    }
    broadcast_environment_change();
    Ok(())
}

#[cfg(windows)]
fn broadcast_environment_change() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
    };
    let wide = wide_null("Environment");
    let mut result = usize::MAX;
    // SAFETY: HWND_BROADCAST 为系统广播句柄；lparam 指向调用期间有效的 NUL 结尾字符串。
    unsafe {
        SendMessageTimeoutW(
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
fn read_scope(machine: bool) -> [Option<String>; 4] {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ,
    };
    let root = if machine {
        HKEY_LOCAL_MACHINE
    } else {
        HKEY_CURRENT_USER
    };
    let subkey_name = if machine {
        MACHINE_ENV_KEY
    } else {
        USER_ENV_KEY
    };
    let subkey = wide_null(subkey_name);
    let mut key = std::ptr::null_mut();
    // SAFETY: 键名以 NUL 结尾；以 KEY_READ 打开目标键，失败时四项全为未设置。
    let status = unsafe { RegOpenKeyExW(root, subkey.as_ptr(), 0, KEY_READ, &raw mut key) };
    if status != 0 {
        tracing::warn!(
            event = "persisted_env_read_failed",
            scope = if machine { "machine" } else { "user" },
            error_code = status,
            "打开持久环境变量注册表键失败"
        );
        return [None, None, None, None];
    }
    let values = PROXY_ENV_NAMES.map(|name| read_value(key, name));
    // SAFETY: key 成功打开后只关闭一次。
    unsafe { RegCloseKey(key) };
    values
}

#[cfg(windows)]
fn read_value(key: windows_sys::Win32::System::Registry::HKEY, name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegQueryValueExW, REG_EXPAND_SZ, REG_SZ};
    let value_name = wide_null(name);
    let mut kind: u32 = 0;
    let mut size: u32 = 0;
    // SAFETY: name 以 NUL 结尾；只探测类型与字节数，不写数据缓冲区。
    let status = unsafe {
        RegQueryValueExW(
            key,
            value_name.as_ptr(),
            std::ptr::null_mut(),
            &raw mut kind,
            std::ptr::null_mut(),
            &raw mut size,
        )
    };
    if status != 0 || (kind != REG_SZ && kind != REG_EXPAND_SZ) {
        return None;
    }
    let mut buffer = vec![0_u16; (size as usize).div_ceil(2).max(1)];
    // SAFETY: buffer 按探测尺寸分配，足以容纳 REG_SZ/REG_EXPAND_SZ 输出。
    let status = unsafe {
        RegQueryValueExW(
            key,
            value_name.as_ptr(),
            std::ptr::null_mut(),
            &raw mut kind,
            buffer.as_mut_ptr().cast(),
            &raw mut size,
        )
    };
    if status != 0 {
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

    fn equivalent(&self, other: &Self) -> bool {
        if self.all || other.all {
            return self.all && other.all;
        }
        self.networks == other.networks
            && self.suffixes.iter().all(|host| other.covers_suffix(host))
            && other.suffixes.iter().all(|host| self.covers_suffix(host))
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
            if address.is_ipv6() {
                continue;
            }
            // 裸 IPv4 也会参与 curl 的域名后缀匹配，精确 IPv4 应写成 /32。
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

fn windows_no_proxy_rules(proxy: &SystemProxy) -> Result<NoProxyRules, &'static str> {
    let mut rules = NoProxyRules::default();
    let entries = proxy.bypass_entries();
    if entries.iter().any(|entry| entry == "*") {
        rules.all = true;
        return Ok(rules);
    }

    for entry in entries {
        if let Ok(address) = entry.parse::<IpAddr>() {
            rules.networks.insert((address, address_bits(address)));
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
            return Err(
                "Windows 例外列表无法等价转换（例如精确主机或 <local>）；保留原 NO_PROXY。",
            );
        }
    }
    Ok(rules)
}

/// 例外与 `NO_PROXY` 的语义比较（PM-02）。
#[must_use]
pub fn check_no_proxy(proxy: &SystemProxy, actual: Option<&str>) -> ProxyCheck {
    let Ok(desired) = windows_no_proxy_rules(proxy) else {
        return ProxyCheck::Unsupported;
    };
    match actual {
        None if !desired.is_empty() => ProxyCheck::Missing,
        Some(value) if value.trim().is_empty() && !desired.is_empty() => ProxyCheck::Empty,
        None => ProxyCheck::Ok,
        Some(value) if value.trim().is_empty() => ProxyCheck::Ok,
        Some(value) => match curl_no_proxy_rules(value) {
            Some(parsed) if desired.equivalent(&parsed) => ProxyCheck::Ok,
            Some(_) => ProxyCheck::Mismatch,
            None => ProxyCheck::Malformed,
        },
    }
}

/// 转换 Windows 例外表；不能等价表示时保留原 `NO_PROXY`（PM-04）。
pub fn no_proxy_syntax(proxy: &SystemProxy) -> Result<Option<String>, String> {
    let rules = windows_no_proxy_rules(proxy).map_err(str::to_owned)?;
    if rules.all {
        return Ok(Some("*".to_owned()));
    }
    if rules.is_empty() {
        return Ok(None);
    }
    let mut tokens = Vec::new();
    for host in &rules.suffixes {
        if rules.covers_subdomain(host) {
            continue;
        }
        tokens.push(format!(".{host}"));
    }
    for (address, _) in &rules.networks {
        let text = address.to_string();
        if address.is_ipv6() {
            tokens.push(text);
        } else {
            tokens.push(format!("{text}/32"));
        }
    }
    Ok(Some(tokens.join(",")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_proxy::SystemProxy;

    fn system(server: &str, bypass: Option<&str>) -> SystemProxy {
        SystemProxy::from_registry_values(1, Some(server), bypass)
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
        assert_eq!(no_proxy_syntax(&bare), Ok(None));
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
            let reason = no_proxy_syntax(&proxy).unwrap_err();
            assert!(reason.contains("保留原 NO_PROXY"));
        }
    }

    // PM-04：Windows 全通配覆盖其他规则，curl 只把独立的 `*` 识别为全通配。
    #[test]
    fn proxy_bypass_preserves_all_hosts() {
        let proxy = system("127.0.0.1:7890", Some("<local>;*;a*b.example"));
        assert_eq!(no_proxy_syntax(&proxy), Ok(Some("*".into())));
        assert_eq!(check_no_proxy(&proxy, Some("*")), ProxyCheck::Ok);
        assert_eq!(
            check_no_proxy(&proxy, Some("*,.example")),
            ProxyCheck::Malformed
        );
        assert_eq!(check_no_proxy(&proxy, Some(" * ")), ProxyCheck::Malformed);
    }

    // PM-04：精确 IP 不得被误写为带端口或可匹配域名后缀的条目。
    #[test]
    fn desired_env_generation() {
        let proxy = system("127.0.0.1:7890", Some("10.0.0.5;[2001:db8::1]:8080"));
        assert_eq!(
            no_proxy_syntax(&proxy),
            Ok(Some("10.0.0.5/32,2001:db8::1".into()))
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("2001:0DB8:0:0::1,10.0.0.5/32")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("2001:db8::1,10.0.0.5")),
            ProxyCheck::Mismatch
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("[2001:db8::1]:8080,10.0.0.5/32")),
            ProxyCheck::Malformed
        );
    }
}
