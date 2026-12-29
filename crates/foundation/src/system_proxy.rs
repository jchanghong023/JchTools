//! P-09 / G-17 系统代理：读取 Windows 当前用户的手动代理设置（Internet 设置的
//! `ProxyEnable` / `ProxyServer` / `ProxyOverride`），供应用自身下载及 Git HTTP(S)
//! 缺省代理共用。代理失败后的直连回退由下载调用方执行；Git 不强制直连。
//!
//! 只支持手动代理：PAC / WPAD 自动配置不在范围内（下载并执行代理脚本会扩大
//! P-03 联网边界）。注册表读取失败一律视为「未启用」，回落直连，不阻塞功能。
//! 本模块不联网，也不引用 `ureq`（P-03 的联网文件白名单不受影响）。

/// `ProxyOverride` 例外表的单条规则。
#[derive(Clone, PartialEq, Eq, Debug)]
enum BypassRule {
    /// `<local>`：不含点的主机名（内网裸名）不走代理；页面转换口径还近似覆盖
    /// 本机回环地址，`<-loopback>` 可关闭该近似。
    Local,
    /// 仅禁止同步时自动补入回环地址，不作为目标主机匹配。
    NoLoopback,
    /// 含 `*` 通配的模式，按大小写不敏感的通配匹配。
    Pattern(String),
    /// 精确主机名（可能带 `:端口`）。
    Exact(String),
}

/// 注册表配置的已知状态；不可读取不能当作已确认缺失。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadStatus {
    Present,
    Missing,
    #[default]
    Unavailable,
}

/// Windows 当前用户手动系统代理的快照（P-09）。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct SystemProxy {
    enabled: bool,
    enable_status: ReadStatus,
    server_status: ReadStatus,
    override_status: ReadStatus,
    /// 各协议实际可用的代理端点，统一为 `http://host:port` 或 `socks5://host:port`。
    http: Option<String>,
    https: Option<String>,
    socks: Option<String>,
    /// 注册表保存的端点文本，包含停用或无效条目，供代理管理页展示。
    display_http: Option<String>,
    display_https: Option<String>,
    display_socks: Option<String>,
    bypass: Vec<BypassRule>,
    local: bool,
    no_loopback: bool,
}

impl SystemProxy {
    /// 由注册表值构造（纯函数，便于测试）。`ProxyEnable` 为 0、`ProxyServer`
    /// 缺失或没有可用端点时 `is_enabled()` 为 false（直连）；展示 getter 仍保留
    /// 注册表保存的端点和例外，供代理管理页显示。
    pub fn from_registry_values(
        enable: u32,
        server: Option<&str>,
        override_list: Option<&str>,
    ) -> SystemProxy {
        let bypass = parse_override(override_list);
        let local = bypass
            .iter()
            .any(|rule| matches!(rule, BypassRule::Local));
        let no_loopback = bypass
            .iter()
            .any(|rule| matches!(rule, BypassRule::NoLoopback));
        let mut proxy = SystemProxy {
            enabled: enable != 0,
            enable_status: ReadStatus::Present,
            server_status: if server.is_some() {
                ReadStatus::Present
            } else {
                ReadStatus::Missing
            },
            override_status: if override_list.is_some() {
                ReadStatus::Present
            } else {
                ReadStatus::Missing
            },
            bypass,
            local,
            no_loopback,
            ..SystemProxy::default()
        };
        let Some(server) = server.map(str::trim).filter(|value| !value.is_empty()) else {
            return proxy;
        };
        if server.contains('=') {
            // 按协议形式：`http=h:p;https=h:p;socks=h:p`（分隔符为分号或空白）。
            for entry in server.split([';', ' ', '\t']) {
                let entry = entry.trim();
                if entry.is_empty() {
                    continue;
                }
                let Some((protocol, target)) = entry.split_once('=') else {
                    continue;
                };
                let protocol = protocol.trim().to_ascii_lowercase();
                let socks = protocol == "socks";
                let endpoint = normalize_host_port(target, socks);
                // registry 的 http=/https= 条目本身都是 HTTP 代理；
                // ftp 条目本应用没有出口（P-03），忽略。
                match (protocol.as_str(), endpoint) {
                    ("http", Some(endpoint)) => {
                        let value = format!("http://{endpoint}");
                        proxy.http = Some(value.clone());
                        proxy.display_http = Some(value);
                    }
                    ("https", Some(endpoint)) => {
                        let value = format!("http://{endpoint}");
                        proxy.https = Some(value.clone());
                        proxy.display_https = Some(value);
                    }
                    ("socks", Some(endpoint)) => {
                        let value = format!("socks5://{endpoint}");
                        proxy.socks = Some(value.clone());
                        proxy.display_socks = Some(value);
                    }
                    ("http", None) => {
                        proxy.http = None;
                        proxy.display_http = Some(entry.to_owned());
                    }
                    ("https", None) => {
                        proxy.https = None;
                        proxy.display_https = Some(entry.to_owned());
                    }
                    ("socks", None) => {
                        proxy.socks = None;
                        proxy.display_socks = Some(entry.to_owned());
                    }
                    _ => {}
                }
            }
        } else if let Some(endpoint) = normalize_host_port(server, false) {
            let value = format!("http://{endpoint}");
            proxy.http = Some(value.clone());
            proxy.https = Some(value.clone());
            proxy.display_http = Some(value.clone());
            proxy.display_https = Some(value);
        } else {
            // 保留注册表原文供展示，不参与选路。
            proxy.display_http = Some(server.to_owned());
            proxy.display_https = Some(server.to_owned());
        }
        proxy
    }

    /// Windows 的手动代理开关，不表示已配置可用地址。
    pub fn manual_proxy_enabled(&self) -> bool {
        self.enabled
    }

    /// 手动代理已开启且至少有一个可用端点，可用于选路。
    pub fn is_enabled(&self) -> bool {
        self.enabled && (self.http.is_some() || self.https.is_some() || self.socks.is_some())
    }

    pub fn enable_read_status(&self) -> ReadStatus {
        self.enable_status
    }

    pub fn server_read_status(&self) -> ReadStatus {
        self.server_status
    }

    pub fn override_read_status(&self) -> ReadStatus {
        self.override_status
    }

    /// 返回未考虑目标例外时实际选择的代理；停用时不返回端点。
    pub fn proxy_for_scheme(&self, scheme: &str) -> Option<&str> {
        if !self.enabled {
            return None;
        }
        if scheme.eq_ignore_ascii_case("https") {
            self.https
                .as_deref()
                .or(self.socks.as_deref())
                .or(self.http.as_deref())
        } else if scheme.eq_ignore_ascii_case("http") {
            self.http
                .as_deref()
                .or(self.socks.as_deref())
                .or(self.https.as_deref())
        } else {
            None
        }
    }

    /// 返回可用 SOCKS 条目，不受手动代理开关影响。
    pub fn configured_socks_endpoint(&self) -> Option<&str> {
        self.socks.as_deref()
    }

    // 覆盖 PM-01：仅供代理管理页只读展示与期望值生成；停用或无效的注册表条目
    // 也返回保存的文本，选路始终使用内部已解析的有效端点。
    pub fn http_endpoint(&self) -> Option<&str> {
        self.display_http.as_deref()
    }

    pub fn https_endpoint(&self) -> Option<&str> {
        self.display_https.as_deref()
    }

    pub fn socks_endpoint(&self) -> Option<&str> {
        self.display_socks.as_deref()
    }

    /// 例外表原始条目（保持注册表顺序）：`<local>`、通配模式或精确主机名。
    pub fn bypass_entries(&self) -> impl Iterator<Item = &str> {
        self.bypass.iter().map(|rule| match rule {
            BypassRule::Local => "<local>",
            BypassRule::NoLoopback => "<-loopback>",
            BypassRule::Pattern(value) | BypassRule::Exact(value) => value.as_str(),
        })
    }

    /// 为目标 URL 选择代理端点：未启用、URL 不可解析或命中例外表时返回
    /// `None`（直连）。https 目标优先 `https=`，其次 `socks=`，再次 `http=`；
    /// http 目标优先 `http=`，其次 `socks=`，再次 `https=`。
    pub fn endpoint_for_url(&self, url: &str) -> Option<String> {
        let request_id = crate::logging::new_operation_id();
        let started = std::time::Instant::now();
        let _scope = tracing::info_span!("proxy", operation_id = %request_id, %request_id, attempt = 1,
            target = %crate::logging::proxy_authority(url), source = "HKCU", auto_discovery = "not_used").entered();
        tracing::debug!(
            event = "proxy_selection_started",
            enabled = self.is_enabled(),
            "选择手动代理"
        );
        let target = split_scheme_host(url);
        let matched = target.as_ref().and_then(|(scheme, host, port)| {
            self.bypass
                .iter()
                .find(|rule| rule_matches(rule, scheme, host, *port))
                .map(rule_log_value)
                .or_else(|| {
                    (self.local && !self.no_loopback && is_loopback_host(host))
                        .then(|| (*host).to_owned())
                })
        });
        let (reason, endpoint) = match target {
            _ if !self.manual_proxy_enabled() => ("disabled", None),
            _ if !self.is_enabled() => ("no_usable_endpoint", None),
            None => ("invalid_target", None),
            Some(_) if matched.is_some() => ("bypass", None),
            Some((scheme, _, _)) => (
                if scheme.eq_ignore_ascii_case("https") {
                    "https_socks_http"
                } else {
                    "http_socks_https"
                },
                self.proxy_for_scheme(scheme),
            ),
        };
        let rule = matched;
        tracing::info!(
            event = "proxy_selection_completed",
            reason,
            rule,
            route = if endpoint.is_some() {
                "proxy"
            } else {
                "direct"
            },
            endpoint = endpoint.map(crate::logging::proxy_authority),
            elapsed_ms = crate::logging::elapsed_ms(started),
            "系统代理候选选择完成"
        );
        endpoint.map(str::to_owned)
    }
}

/// 读取当前用户的 Internet 设置并构造快照；非 Windows 平台恒为未启用
/// （P-07：仅支持 Windows，此分支只服务本地编译）。
#[cfg(windows)]
pub fn read() -> SystemProxy {
    read_values(windows_sys::Win32::System::Registry::RegGetValueW)
}

#[cfg(windows)]
use crate::RegistryQuery;

#[cfg(windows)]
fn read_values(query: RegistryQuery) -> SystemProxy {
    let _scope = crate::logging::operation_span("system_proxy", "read").entered();
    let path = wide_null(INTERNET_KEY);
    let enable = read_registry_dword(query, &path, "ProxyEnable");
    let server = read_registry_string(query, &path, "ProxyServer");
    let override_list = read_registry_string(query, &path, "ProxyOverride");
    let enable_status = read_status(&enable);
    let server_status = read_status(&server);
    let override_status = read_status(&override_list);
    let enable = enable.unwrap_or(0);
    let result = SystemProxy {
        enable_status,
        server_status,
        override_status,
        ..SystemProxy::from_registry_values(
            enable,
            server.as_deref().ok(),
            override_list.as_deref().ok(),
        )
    };
    tracing::info!(
        event = "proxy_settings_loaded",
        enable,
        effective = result.is_enabled(),
        http = result
            .display_http
            .as_deref()
            .map(crate::logging::proxy_authority),
        https = result
            .display_https
            .as_deref()
            .map(crate::logging::proxy_authority),
        socks = result
            .display_socks
            .as_deref()
            .map(crate::logging::proxy_authority),
        bypass_count = result.bypass.len(),
        "已解析手动代理配置"
    );
    result
}

#[cfg(not(windows))]
pub fn read() -> SystemProxy {
    SystemProxy::default()
}

/// 从 HTTP(S) URL 提取协议、主机和实际端口（省略端口时使用协议默认值）。
fn split_scheme_host(url: &str) -> Option<(&str, &str, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else if scheme.eq_ignore_ascii_case("http") {
        80
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host, port) = split_host_port(host_port)?;
    let host = host.trim_end_matches('.');
    (!host.is_empty()).then_some((scheme, host, port.unwrap_or(default_port)))
}

/// 兼容带协议前缀的手动代理。禁止把凭据、路径或不同传输协议拼入代理 URL。
fn normalize_host_port(target: &str, socks: bool) -> Option<String> {
    let raw = target.trim();
    let authority = if let Some((scheme, rest)) = raw.split_once("://") {
        if !scheme.eq_ignore_ascii_case(if socks { "socks5" } else { "http" }) {
            return None;
        }
        rest.strip_suffix('/').unwrap_or(rest)
    } else {
        raw
    };
    if authority.is_empty()
        || authority.contains(['/', '\\', '@', '?', '#', '%', ';'])
        || authority
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    Some(authority.to_owned())
}

/// 解析 `ProxyOverride`，保留回环否定标记和端口限定供命令行转换判断。
fn parse_override(override_list: Option<&str>) -> Vec<BypassRule> {
    let Some(list) = override_list else {
        return Vec::new();
    };
    list.split([';', ' ', '\t'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let lowered = entry.to_ascii_lowercase();
            if lowered == "<local>" {
                BypassRule::Local
            } else if lowered == "<-loopback>" {
                BypassRule::NoLoopback
            } else if lowered.contains('*') {
                BypassRule::Pattern(lowered)
            } else {
                BypassRule::Exact(lowered)
            }
        })
        .collect()
}

/// 方括号内是 IPv6 字面量；裸 IPv6 例外不带端口。畸形限定不退化为无端口例外。
pub(crate) fn split_host_port(value: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = if let Some(rest) = value.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if tail.is_empty() {
            return Some((host, None));
        }
        (host, tail.strip_prefix(':')?)
    } else if let Some((host, port)) = value.split_once(':') {
        if port.contains(':') {
            return Some((value, None));
        }
        (host, port)
    } else {
        return Some((value, None));
    };
    if !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((host, Some(port.parse().ok()?)))
}

/// `*.suffix` 保留点边界；其他星号按通配处理。不放宽端口或协议限定。
fn rule_matches(rule: &BypassRule, scheme: &str, host: &str, port: u16) -> bool {
    let entry = match rule {
        BypassRule::Local => return !host.contains(['.', ':']),
        BypassRule::NoLoopback => return false,
        BypassRule::Pattern(entry) | BypassRule::Exact(entry) => entry,
    };
    let entry = if let Some((required_scheme, entry)) = entry.split_once("://") {
        if !scheme.eq_ignore_ascii_case(required_scheme) {
            return false;
        }
        entry
    } else {
        entry
    };
    let Some((pattern, required_port)) = split_host_port(entry) else {
        return false;
    };
    if required_port.is_some_and(|required| required != port) {
        return false;
    }
    let pattern = pattern.trim_end_matches('.');
    if matches!(rule, BypassRule::Exact(_)) {
        return host.eq_ignore_ascii_case(pattern)
            || (pattern.contains(':')
                && pattern
                    .parse::<std::net::Ipv6Addr>()
                    .is_ok_and(|address| host.parse() == Ok(address)));
    }
    if let Some(suffix) = pattern
        .strip_prefix("*.")
        .filter(|suffix| !suffix.contains('*'))
    {
        return host.eq_ignore_ascii_case(suffix)
            || host
                .len()
                .checked_sub(suffix.len())
                .and_then(|index| host.split_at_checked(index))
                .is_some_and(|(prefix, tail)| {
                    prefix.ends_with('.') && tail.eq_ignore_ascii_case(suffix)
                });
    }
    wildcard_match(pattern, host)
}

/// `<local>` 模式下按页面转换口径近似覆盖本机回环地址；`<-loopback>` 明确关闭。
fn is_loopback_host(host: &str) -> bool {
    ["localhost", "loopback", "127.0.0.1", "::1"]
        .iter()
        .any(|name| host.eq_ignore_ascii_case(name))
}

fn rule_log_value(rule: &BypassRule) -> String {
    match rule {
        BypassRule::Local => "<local>".to_owned(),
        BypassRule::NoLoopback => "<-loopback>".to_owned(),
        BypassRule::Pattern(value) | BypassRule::Exact(value) => {
            crate::logging::proxy_authority(value)
        }
    }
}

/// 通配匹配（`*` 匹配任意序列，含空序列；其余字符精确相等；大小写不敏感）。
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let (mut p, mut t) = (0_usize, 0_usize);
    let (mut star, mut mark) = (usize::MAX, 0_usize);
    while t < text.len() {
        if p < pattern.len()
            && (pattern[p] == b'*' || pattern[p].eq_ignore_ascii_case(&text[t]))
        {
            if pattern[p] == b'*' {
                star = p;
                mark = t;
                p += 1;
            } else {
                p += 1;
                t += 1;
            }
        } else if star != usize::MAX {
            mark += 1;
            t = mark;
            p = star + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(windows)]
const INTERNET_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

#[cfg(windows)]
fn registry_scope(name: &str, kind: &str) -> tracing::span::EnteredSpan {
    let scope = tracing::info_span!("proxy_registry", request_id = %crate::logging::new_operation_id(),
        attempt = 1, root = "HKCU", subkey = INTERNET_KEY, view = "default", value_name = name, value_type = kind).entered();
    tracing::debug!(event = "registry_read_started", "读取系统代理设置");
    scope
}

#[cfg(windows)]
fn read_status<T>(value: &Result<T, u32>) -> ReadStatus {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
    match value {
        Ok(_) => ReadStatus::Present,
        Err(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => ReadStatus::Missing,
        Err(_) => ReadStatus::Unavailable,
    }
}

#[cfg(windows)]
fn read_registry_dword(query: RegistryQuery, path: &[u16], name: &str) -> Result<u32, u32> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let _scope = registry_scope(name, "REG_DWORD");
    let started = std::time::Instant::now();
    let key = wide_null(name);
    let mut value = 0_u32;
    let mut size = 4;
    // SAFETY: key/path 均以 NUL 结尾；value 和 size 是有效的 DWORD 输出。
    let status = unsafe {
        query(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            key.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut value).cast(),
            &raw mut size,
        )
    };
    let status = checked_read_size(status, size == 4);
    let result = (status == 0).then_some(value);
    registry_result(
        "value",
        status,
        started,
        result.map(|v| v.to_string()).as_deref(),
    );
    result.ok_or(status)
}

#[cfg(windows)]
fn checked_read_size(status: u32, valid: bool) -> u32 {
    if status == 0 && !valid {
        windows_sys::Win32::Foundation::ERROR_INVALID_DATA
    } else {
        status
    }
}

#[cfg(windows)]
fn read_registry_string(query: RegistryQuery, path: &[u16], name: &str) -> Result<String, u32> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let key = wide_null(name);
    read_string_with(name, |buffer, size| {
        // SAFETY: path/key 以 NUL 结尾；buffer 为空或容量至少为 size 字节。
        unsafe {
            query(
                HKEY_CURRENT_USER,
                path.as_ptr(),
                key.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buffer.map_or(std::ptr::null_mut(), |data| data.as_mut_ptr().cast()),
                size,
            )
        }
    })
}

#[cfg(windows)]
fn read_string_with(
    name: &str,
    mut query: impl FnMut(Option<&mut [u16]>, &mut u32) -> u32,
) -> Result<String, u32> {
    let is_server = name == "ProxyServer";
    let _scope = registry_scope(name, "REG_SZ");
    let started = std::time::Instant::now();
    let mut size = 0;
    let status = query(None, &mut size);
    let status = checked_read_size(status, size % 2 == 0);
    if status != 0 {
        registry_result("size", status, started, None);
        return Err(status);
    }
    tracing::debug!(
        event = "registry_size_received",
        size,
        status,
        "注册表值长度已返回"
    );
    let capacity = size;
    let mut buffer = vec![0_u16; (capacity as usize / 2).max(1)];
    let status = query(Some(&mut buffer), &mut size);
    let status = checked_read_size(status, size <= capacity && size % 2 == 0);
    if status != 0 {
        registry_result("value", status, started, None);
        return Err(status);
    }
    let buffer = &buffer[..size as usize / 2];
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    let value = String::from_utf16_lossy(&buffer[..len]);
    let summary = registry_string_summary(is_server, &value);
    registry_result(
        "value",
        status,
        started,
        Some(if value.is_empty() { "" } else { &summary }),
    );
    Ok(value)
}

/// 注册表字符串的脱敏摘要：ProxyServer 按协议条目保留 scheme 与端点主机。
fn registry_string_summary(is_server: bool, value: &str) -> String {
    value
        .split(';')
        .map(|entry| {
            if is_server {
                if let Some((scheme, address)) = entry.split_once('=') {
                    if matches!(scheme.trim(), "http" | "https" | "socks") {
                        return format!("{scheme}={}", crate::logging::proxy_authority(address));
                    }
                }
            }
            crate::logging::proxy_authority(entry)
        })
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(windows)]
fn registry_result(stage: &str, status: u32, started: std::time::Instant, value: Option<&str>) {
    let elapsed_ms = crate::logging::elapsed_ms(started);
    if matches!(status, 0 | 2 | 3) {
        tracing::debug!(
            event = "registry_read_completed",
            stage,
            status,
            value,
            elapsed_ms,
            state = if status == 0 { "present" } else { "missing" },
            "代理注册表读取结束"
        );
    } else {
        tracing::warn!(
            event = "registry_read_failed",
            stage,
            error_code = status,
            elapsed_ms,
            decision = "use_default",
            "无法读取代理配置，使用缺省值"
        );
    }
}

#[cfg(windows)]
fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(all(test, windows))]
mod tests_registry;

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests {
    use super::SystemProxy;

    // P-09：带协议前缀和分区域配置仍须按系统例外选路。
    #[test]
    fn explicit_http_prefix_and_regional_endpoints_share_bypass_rules() {
        for entry in [
            "http://east.corp.example:8080",
            "https=http://east.corp.example:8080/;http=west:3128",
        ] {
            let settings = SystemProxy::from_registry_values(
                1,
                Some(entry),
                Some("*.corp.example;100.10*;<local>"),
            );
            assert_eq!(
                settings
                    .endpoint_for_url("https://maven.cnb.cool")
                    .as_deref(),
                Some("http://east.corp.example:8080")
            );
            assert_eq!(settings.endpoint_for_url("https://git.corp.example"), None);
            assert_eq!(settings.endpoint_for_url("https://100.102.1.1"), None);
        }
        for invalid in [
            "https://proxy:8080",
            "http://proxy/path",
            "user:password@proxy:8080",
        ] {
            assert!(!SystemProxy::from_registry_values(1, Some(invalid), None).is_enabled());
        }
    }

    // 覆盖 P-09：整体 ProxyServer 同时作为 http 与 https 出口；例外表命中则直连。
    #[test]
    fn single_server_applies_to_all_protocols_and_respects_bypass() {
        let proxy =
            SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), Some("localhost;<local>"));
        assert_eq!(
            proxy.endpoint_for_url("https://github.com/owner/repo/releases/tag/v1"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            proxy.endpoint_for_url("http://example.com/a"),
            Some("http://127.0.0.1:7890".to_string())
        );
        // <local>：无点主机直连；localhost 精确例外直连。
        assert_eq!(proxy.endpoint_for_url("http://intranet/wiki"), None);
        assert_eq!(proxy.endpoint_for_url("https://LOCALHOST:8443/x"), None);
    }

    // 覆盖 P-09：按协议条目各自成端点，socks 条目映射为 socks5://；
    // https 目标缺 https= 条目时按 https → socks → http 顺序回退。
    #[test]
    fn per_protocol_entries_select_endpoint_by_target_scheme() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("http=10.0.0.1:80;https=10.0.0.2:443;socks=[::1]:1080"),
            None,
        );
        assert_eq!(
            proxy.endpoint_for_url("https://github.com/a"),
            Some("http://10.0.0.2:443".to_string())
        );
        assert_eq!(
            proxy.endpoint_for_url("http://example.com/a"),
            Some("http://10.0.0.1:80".to_string())
        );

        let socks_only =
            SystemProxy::from_registry_values(1, Some("http=h:1;socks=127.0.0.1:1080"), None);
        assert_eq!(
            socks_only.endpoint_for_url("https://github.com/a"),
            Some("socks5://127.0.0.1:1080".to_string())
        );
    }

    // 覆盖 P-09：ProxyEnable=0、ProxyServer 缺失或不可解析时一律直连，
    // 不因注册表异常阻塞功能。
    #[test]
    fn disabled_or_unparseable_registry_falls_back_to_direct() {
        for (enable, server) in [
            (0, Some("127.0.0.1:7890")),
            (1, None),
            (1, Some("  ")),
            (1, Some("bad value/with path")),
        ] {
            let proxy = SystemProxy::from_registry_values(enable, server, None);
            assert!(
                !proxy.is_enabled(),
                "应视为未启用：enable={enable} server={server:?}"
            );
            assert_eq!(proxy.endpoint_for_url("https://github.com/a"), None);
        }
    }

    // 覆盖 PM-01：只读 getter 断言三种注册表形态（单端点、按协议、未启用）。
    #[test]
    fn endpoint_getters_reflect_registry_forms() {
        let single = SystemProxy::from_registry_values(
            1,
            Some("127.0.0.1:7890"),
            Some("<local>;*.Corp.Example;[::1]:8080"),
        );
        assert_eq!(single.http_endpoint(), Some("http://127.0.0.1:7890"));
        assert_eq!(single.https_endpoint(), Some("http://127.0.0.1:7890"));
        assert_eq!(single.socks_endpoint(), None);
        assert_eq!(
            single.bypass_entries().collect::<Vec<_>>(),
            ["<local>", "*.corp.example", "[::1]:8080"]
        );
        let per_protocol = SystemProxy::from_registry_values(
            1,
            Some("http=10.0.0.1:8080;https=10.0.0.2:8443;socks=10.0.0.3:1080"),
            None,
        );
        assert_eq!(per_protocol.http_endpoint(), Some("http://10.0.0.1:8080"));
        assert_eq!(per_protocol.https_endpoint(), Some("http://10.0.0.2:8443"));
        assert_eq!(per_protocol.socks_endpoint(), Some("socks5://10.0.0.3:1080"));
        assert!(per_protocol.bypass_entries().next().is_none());
        let disabled = SystemProxy::from_registry_values(
            0,
            Some("127.0.0.1:7890"),
            Some("*.corp.example;<local>"),
        );
        assert_eq!(disabled.http_endpoint(), Some("http://127.0.0.1:7890"));
        assert_eq!(disabled.https_endpoint(), Some("http://127.0.0.1:7890"));
        assert_eq!(disabled.socks_endpoint(), None);
        assert_eq!(
            disabled.bypass_entries().collect::<Vec<_>>(),
            ["*.corp.example", "<local>"]
        );
        assert!(!disabled.is_enabled());
    }

    #[test]
    fn invalid_registry_entries_remain_visible_without_entering_routing() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("http=ok:8080;https=https://bad:443;socks=http://bad:1080"),
            None,
        );
        assert_eq!(proxy.http_endpoint(), Some("http://ok:8080"));
        assert_eq!(proxy.https_endpoint(), Some("https=https://bad:443"));
        assert_eq!(proxy.socks_endpoint(), Some("socks=http://bad:1080"));
        assert_eq!(
            proxy.endpoint_for_url("https://github.com/"),
            Some("http://ok:8080".to_string())
        );

        let invalid =
            SystemProxy::from_registry_values(1, Some("bad value/with path"), Some("*.corp.example"));
        assert_eq!(invalid.http_endpoint(), Some("bad value/with path"));
        assert_eq!(invalid.https_endpoint(), Some("bad value/with path"));
        assert_eq!(invalid.socks_endpoint(), None);
        assert_eq!(
            invalid.bypass_entries().collect::<Vec<_>>(),
            ["*.corp.example"]
        );
        assert!(!invalid.is_enabled());
        assert!(invalid.manual_proxy_enabled());
        assert_eq!(invalid.endpoint_for_url("https://github.com/"), None);
        assert_eq!(invalid.endpoint_for_url("http://github.com/"), None);
    }

    // 覆盖 P-09：例外表通配（*.suffix、前缀段）与带端口精确条目的匹配口径。
    #[test]
    fn bypass_wildcards_match_windows_style_patterns() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("127.0.0.1:7890"),
            Some("*.corp.example;192.168.*;proxyhost:443"),
        );
        assert_eq!(
            proxy.endpoint_for_url("https://git.CORP.example/repo.git"),
            None
        );
        assert_eq!(
            proxy.endpoint_for_url("https://a.b.corp.example/repo.git"),
            None
        );
        assert_eq!(proxy.endpoint_for_url("http://192.168.1.23/git"), None);
        // *.corp.example 需按点边界匹配：xcorp.example 不命中，仍走代理。
        assert_eq!(
            proxy.endpoint_for_url("https://xcorp.example/repo.git"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            proxy.endpoint_for_url("https://proxyhost/repo.git"),
            None,
            "精确条目带端口时按主机名命中"
        );
        assert_eq!(
            proxy.endpoint_for_url("https://github.com/a"),
            Some("http://127.0.0.1:7890".to_string())
        );

        // P-09：多星号例外不能误走字面后缀快径。
        let multiple_wildcards =
            SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), Some("*.corp.*"));
        assert_eq!(
            multiple_wildcards.endpoint_for_url("https://git.corp.example/repo.git"),
            None,
            "多星号例外应按通配匹配，目标直连"
        );
        assert_eq!(
            multiple_wildcards.endpoint_for_url("https://xcorp.example/repo.git"),
            Some("http://127.0.0.1:7890".to_string()),
            "多星号例外仍须保留字面点边界"
        );

    }

    #[test]
    fn port_restricted_bypass_preserves_default_and_explicit_ports() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("127.0.0.1:7890"),
            Some("img.example:443;github.com:8443;*.corp.example:8443;intranet:80;[::1]:8080;https://secure.example:8443"),
        );
        for url in [
            "https://img.example/start",
            "https://IMG.EXAMPLE.:443/next",
            "https://github.com:8443/",
            "https://files.corp.example:8443/",
            "https://corp.example:8443/",
            "http://intranet/",
            "http://[::1]:8080/",
            "https://secure.example:8443/",
        ] {
            assert_eq!(proxy.endpoint_for_url(url), None, "{url}");
        }
        for url in [
            "https://img.example:8443/redirected",
            "https://github.com/",
            "https://files.corp.example/",
            "https://xcorp.example:8443/",
            "https://intranet/",
            "http://[::1]:8081/",
            "https://[::1]/",
            "http://secure.example:8443/",
        ] {
            assert_eq!(
                proxy.endpoint_for_url(url).as_deref(),
                Some("http://127.0.0.1:7890"),
                "{url}"
            );
        }
    }

    // 无端口限定的方括号 IPv6 条目仍覆盖同一主机的所有端口。
    #[test]
    fn ipv6_bracket_bypass_entries_match_bare_url_host() {
        // 例外表只写方括号形态（WinInet 的 IPv6 常见写法）；裸写 `::1` 本就
        // 按整串比较命中，不在此重复覆盖。
        let proxy =
            SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), Some("[::1]"));
        assert_eq!(proxy.endpoint_for_url("http://[::1]:9999/x"), None);
        assert_eq!(proxy.endpoint_for_url("https://[::1]/a"), None);
        assert_eq!(proxy.endpoint_for_url("https://[::1]:8080/git"), None);
        // 同主机 IPv6 目标之外的地址仍走代理，不因方括号条目扩大例外范围。
        assert_eq!(
            proxy.endpoint_for_url("https://[::2]/a"),
            Some("http://127.0.0.1:7890".to_string())
        );
    }

    #[test]
    fn equivalent_ipv6_bypass_preserves_scheme_and_port() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("p:1"),
            Some("https://[2001:0db8:0:0:0:0:0:1]:443;2001:db8::2"),
        );
        assert_eq!(proxy.endpoint_for_url("https://[2001:db8::1]/"), None);
        assert_eq!(proxy.endpoint_for_url("http://[2001:0db8:0:0:0:0:0:2]:81/"), None);
        for url in [
            "http://[2001:db8::1]:443/",
            "https://[2001:db8::1]:8443/",
            "https://[2001:db8::3]/",
        ] {
            assert_eq!(proxy.endpoint_for_url(url).as_deref(), Some("http://p:1"));
        }
    }

    // 覆盖 P-09：精确 IPv6 或畸形端口条目不能按首个冒号截成另一主机，
    // 否则未命中 ProxyOverride 的下载请求会意外绕过系统代理。
    #[test]
    fn exact_bypass_does_not_expand_colon_entries_to_other_hosts() {
        for (rule, unrelated, matched) in [
            (
                "2001:db8::1",
                "https://2001/repo",
                Some("https://[2001:db8::1]/repo"),
            ),
            ("example.com:bad", "https://example.com/repo", None),
        ] {
            let proxy = SystemProxy::from_registry_values(1, Some("p:1"), Some(rule));
            assert_eq!(
                proxy.endpoint_for_url(unrelated),
                Some("http://p:1".to_string()),
                "精确规则不能扩大到其他主机：{rule}"
            );
            if let Some(url) = matched {
                assert_eq!(proxy.endpoint_for_url(url), None);
            }
        }
    }

    // 覆盖 PM-02/PM-04：<local> 的近似回环范围与转换目标一致，<-loopback> 仅去掉地址。
    #[test]
    fn local_bypass_covers_approximate_loopback_unless_loopback_opted_out() {
        let proxy = SystemProxy::from_registry_values(1, Some("p:1"), Some("<local>"));
        for url in [
            "http://intranet/wiki",
            "http://localhost/wiki",
            "http://loopback/wiki",
            "https://127.0.0.1/repo",
            "https://[::1]/repo",
        ] {
            assert_eq!(proxy.endpoint_for_url(url), None, "{url}");
        }
        assert_eq!(
            proxy.endpoint_for_url("https://[2001:db8::1]/repo"),
            Some("http://p:1".to_string()),
            "<local> 不扩大到非回环 IPv6"
        );

        let opted_out =
            SystemProxy::from_registry_values(1, Some("p:1"), Some("<local>;<-loopback>"));
        for url in [
            "https://127.0.0.1/repo",
            "https://[::1]/repo",
            "https://[2001:db8::1]/repo",
        ] {
            assert_eq!(
                opted_out.endpoint_for_url(url),
                Some("http://p:1".to_string()),
                "{url}"
            );
        }
        assert_eq!(opted_out.endpoint_for_url("http://localhost/wiki"), None);
        assert_eq!(opted_out.endpoint_for_url("http://loopback/wiki"), None);
    }

    #[test]
    fn protocol_entries_reject_mismatched_schemes_and_unknown_protocols() {
        // 未知协议条目被忽略；其余条目为空时整体不可用。
        let ftp_only = SystemProxy::from_registry_values(1, Some("ftp=proxy:21"), None);
        assert!(!ftp_only.is_enabled());
        // socks 条目只接受 socks5 前缀，http 条目只接受 http 前缀。
        let mismatched = SystemProxy::from_registry_values(
            1,
            Some("socks=http://h:1080;https=https://h:443"),
            None,
        );
        assert!(!mismatched.is_enabled());
        let socks5 = SystemProxy::from_registry_values(1, Some("socks=socks5://h:1080"), None);
        assert_eq!(socks5.socks_endpoint(), Some("socks5://h:1080"));
        // 协议名大小写不敏感，空白分隔与空段不影响解析。
        let mixed =
            SystemProxy::from_registry_values(1, Some(" HTTP=h1:80;;\tSoCkS=h2:1080 "), None);
        assert_eq!(mixed.http_endpoint(), Some("http://h1:80"));
        assert_eq!(mixed.socks_endpoint(), Some("socks5://h2:1080"));
    }

    #[test]
    fn endpoint_fallback_order_covers_single_protocol_proxies() {
        let https_only =
            SystemProxy::from_registry_values(1, Some("https=secure:443"), None);
        assert_eq!(
            https_only.endpoint_for_url("http://example.com/a"),
            Some("http://secure:443".to_string()),
            "http 目标在 http/socks 缺失时回退 https 端点"
        );
        let http_only = SystemProxy::from_registry_values(1, Some("http=plain:80"), None);
        assert_eq!(
            http_only.endpoint_for_url("https://example.com/a"),
            Some("http://plain:80".to_string()),
            "https 目标在 https/socks 缺失时回退 http 端点"
        );
        assert_eq!(https_only.endpoint_for_url("not-a-url"), None);
    }

    #[test]
    fn override_entries_keep_unparseable_port_forms_verbatim() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("p:1"),
            Some("[::1;host:80x;host:;:80;ok.example:443"),
        );
        assert_eq!(
            proxy.bypass_entries().collect::<Vec<_>>(),
            ["[::1", "host:80x", "host:", ":80", "ok.example:443"]
        );
        assert_eq!(proxy.endpoint_for_url("https://ok.example/a"), None);
    }

    #[test]
    fn host_normalization_rejects_authority_decorations() {
        for target in [
            "",
            "http://",
            "https://h:1",
            "h:1/path",
            r"h:1\path",
            "user@h:1",
            "h:1?query",
            "h:1#frag",
            "h%3a1",
            "h:1;param",
            "h :1",
            "http://h:1//",
        ] {
            assert_eq!(
                super::normalize_host_port(target, false),
                None,
                "应拒绝：{target:?}"
            );
        }
        assert_eq!(
            super::normalize_host_port("http://h:1/", false),
            Some("h:1".to_string())
        );
        assert_eq!(
            super::normalize_host_port("socks5://h:1080", true),
            Some("h:1080".to_string())
        );
        assert_eq!(super::split_scheme_host("http://:8080"), None);
        assert_eq!(super::split_scheme_host("http://"), None);
        assert_eq!(super::split_scheme_host("noscheme"), None);
    }

    #[test]
    fn registry_summary_redacts_server_credentials() {
        assert_eq!(
            super::registry_string_summary(true, "http=user:secret@proxy.internal:8080;socks=bob@host:1080"),
            "http=proxy.internal:8080;socks=host:1080"
        );
        assert_eq!(
            super::registry_string_summary(true,             "ftp=user@host:21"),
            "host:21"
        );
        assert_eq!(
            super::registry_string_summary(false, "*.local;user@host:8080"),
            "*.local;host:8080"
        );
        assert_eq!(super::registry_string_summary(false, ""), "[invalid_endpoint]");
    }

    #[cfg(windows)]
    pub(super) fn capture_logs<T>(action: impl FnOnce() -> T) -> (T, String) {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::layer::SubscriberExt;

        #[derive(Clone)]
        struct VecWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for VecWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl tracing_subscriber::fmt::MakeWriter<'_> for VecWriter {
            type Writer = Self;
            fn make_writer(&self) -> Self {
                self.clone()
            }
        }

        let captured = Arc::new(Mutex::new(Vec::new()));
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry().with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(VecWriter(captured.clone())),
            ),
        );
        let result = tracing::dispatcher::with_default(&dispatch, action);
        let bytes = std::mem::take(&mut *captured.lock().unwrap());
        (result, String::from_utf8(bytes).unwrap())
    }

    #[cfg(windows)]
    #[test]
    fn registry_result_logs_each_status_class_without_reading_registry() {
        let ((), text) = capture_logs(|| {
            for status in [0, 2, 3] {
                super::registry_result("value", status, std::time::Instant::now(), Some("x"));
            }
            super::registry_result("value", 5, std::time::Instant::now(), None);
        });
        assert_eq!(text.matches("registry_read_completed").count(), 3, "{text}");
        assert_eq!(text.matches("registry_read_failed").count(), 1, "{text}");
        assert!(text.contains("state=\"present\"") || text.contains("state=present"), "{text}");
        assert_eq!(super::wide_null("ab"), vec![b'a' as u16, b'b' as u16, 0]);
    }

    #[test]
    fn wildcard_match_backtracks_and_ignores_case() {
        assert!(super::wildcard_match("*", ""));
        assert!(super::wildcard_match("a*c", "abbbc"));
        assert!(super::wildcard_match("a*c*e", "abcde"));
        assert!(super::wildcard_match("*.EXAMPLE", "x.example"));
        assert!(!super::wildcard_match("a*c", "abbbd"));
        assert!(!super::wildcard_match("abc", "abcd"));
        assert!(!super::wildcard_match("abcd", "abc"));
    }

    // 覆盖 P-09：URL 主机解析覆盖 userinfo、端口、IPv6 与尾点 FQDN 形态。
    #[test]
    fn url_host_extraction_handles_common_authority_forms() {
        let proxy = SystemProxy::from_registry_values(1, Some("p:1"), Some("github.com"));
        for url in [
            "https://user:pass@GitHub.com.:443/owner/repo",
            "https://github.com/owner/repo?x=1#frag",
            "HTTP://github.com/a",
        ] {
            assert_eq!(
                proxy.endpoint_for_url(url),
                None,
                "应命中 github.com 例外：{url}"
            );
        }
        assert_eq!(proxy.endpoint_for_url("not-a-url"), None);
    }
}
